//! Zero-dependency loopback-only HTTP/1.1 telemetry server built solely on
//! `tokio::net::TcpListener`, `tokio::io`, `serde_json`, and `chrono`.
//!
//! All handlers read lock-free `EngineTelemetry`, `Arc<LatencyMonitor>`, and
//! `SnapshotReader<RuntimeTruthStatus>` snapshots without ever acquiring `Mutex<Engine>`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use engine::latency_monitor::LatencyMonitor;
use engine::telemetry::{
    EngineTelemetry, HotCountersSnapshot, ReadinessDetail, SelectivityCountersAtomic,
    SelectivityCountersSnapshot,
};
use engine::{RuntimeTruthStatus, TradingMode};
use hft_core::{now_micros, LatencyStage};
use serde::{Deserialize, Serialize};
use snapshot::SnapshotReader;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Default loopback bind address preserving PR #1494's security posture.
pub const DEFAULT_TELEMETRY_BIND_ADDRESS: &str = "127.0.0.1";
/// Default HTTP port matching `Dockerfile.trading` and `trading-ecs-runtime.sh`.
pub const DEFAULT_TELEMETRY_PORT: u16 = 9090;
/// Maximum HTTP request header size accepted per connection (4 KiB).
pub const MAX_HEADER_BYTES: usize = 4_096;
/// Default per-connection I/O timeout (2 seconds).
pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum concurrent probe connections.
pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 16;

/// Configuration for the loopback-only HTTP/1.1 telemetry server.
#[derive(Debug, Clone)]
pub struct TelemetryHttpConfig {
    pub bind_address: String,
    pub port: u16,
    pub readiness_max_idle_secs: u64,
    pub readiness_max_utilization: f64,
    pub max_concurrent_connections: usize,
    pub connection_timeout: Duration,
}

impl Default for TelemetryHttpConfig {
    fn default() -> Self {
        Self::loopback(DEFAULT_TELEMETRY_PORT)
    }
}

impl TelemetryHttpConfig {
    pub fn loopback(port: u16) -> Self {
        Self {
            bind_address: DEFAULT_TELEMETRY_BIND_ADDRESS.to_string(),
            port,
            readiness_max_idle_secs: 5,
            readiness_max_utilization: 0.9,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            connection_timeout: DEFAULT_CONNECTION_TIMEOUT,
        }
    }

    pub fn with_bind_address(mut self, bind_address: impl Into<String>) -> Self {
        self.bind_address = bind_address.into();
        self
    }

    pub fn bind_socket_string(&self) -> String {
        format!("{}:{}", self.bind_address, self.port)
    }
}

/// Lock-free handles read by the HTTP/1.1 server on every probe request.
#[derive(Clone)]
pub struct TelemetryHttpState {
    pub telemetry: Arc<EngineTelemetry>,
    pub latency_monitor: Arc<LatencyMonitor>,
    pub runtime_truth_reader: Arc<dyn SnapshotReader<RuntimeTruthStatus>>,
    pub extra_selectivity: Vec<Arc<SelectivityCountersAtomic>>,
}

impl TelemetryHttpState {
    pub fn new(
        telemetry: Arc<EngineTelemetry>,
        latency_monitor: Arc<LatencyMonitor>,
        runtime_truth_reader: Arc<dyn SnapshotReader<RuntimeTruthStatus>>,
    ) -> Self {
        Self {
            telemetry,
            latency_monitor,
            runtime_truth_reader,
            extra_selectivity: Vec::new(),
        }
    }

    pub fn with_extra_selectivity(mut self, sources: Vec<Arc<SelectivityCountersAtomic>>) -> Self {
        self.extra_selectivity = sources;
        self
    }

    fn aggregate_selectivity(&self) -> SelectivityCountersSnapshot {
        let mut total = self.telemetry.selectivity.snapshot();
        for source in &self.extra_selectivity {
            if !Arc::ptr_eq(source, &self.telemetry.selectivity) {
                total = total.saturating_add(source.snapshot());
            }
        }
        total
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
    pub version: String,
    pub timestamp: String,
    pub is_running: bool,
    pub uptime_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessResponse {
    pub status: String,
    pub detail: ReadinessDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageLatencyMetrics {
    pub count: u64,
    pub mean_us: f64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyMetricsSection {
    pub ingestion: Option<StageLatencyMetrics>,
    pub aggregation: Option<StageLatencyMetrics>,
    pub strategy: Option<StageLatencyMetrics>,
    pub risk: Option<StageLatencyMetrics>,
    pub execution: Option<StageLatencyMetrics>,
    pub submission: Option<StageLatencyMetrics>,
    pub end_to_end: Option<StageLatencyMetrics>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeMetricsSection {
    pub is_running: bool,
    pub trading_mode: TradingMode,
    pub risk_halted: bool,
    pub queue_utilization: f64,
    pub uptime_seconds: u64,
    pub consumers_count: usize,
    pub strategies_count: usize,
    pub execution_clients_count: usize,
    pub reconciliation_complete: bool,
    pub reconciliation_healthy: bool,
    pub runtime_truth_observed_at_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsJsonResponse {
    pub counters: HotCountersSnapshot,
    pub selectivity_counters: SelectivityCountersSnapshot,
    pub latency_us: LatencyMetricsSection,
    pub runtime: RuntimeMetricsSection,
}

/// A bound HTTP/1.1 listener ready to serve lock-free telemetry endpoints.
pub struct BoundTelemetryHttpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    config: Arc<TelemetryHttpConfig>,
    state: Arc<TelemetryHttpState>,
}

impl BoundTelemetryHttpServer {
    pub async fn bind(
        config: TelemetryHttpConfig,
        state: TelemetryHttpState,
    ) -> std::io::Result<Self> {
        let addr_str = config.bind_socket_string();
        let listener = TcpListener::bind(&addr_str).await?;
        let local_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            local_addr,
            config: Arc::new(config),
            state: Arc::new(state),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn serve(self) -> std::io::Result<()> {
        let (_tx, rx) = oneshot::channel();
        self.serve_with_shutdown(rx).await
    }

    pub async fn serve_with_shutdown(
        self,
        mut shutdown: oneshot::Receiver<()>,
    ) -> std::io::Result<()> {
        let semaphore = Arc::new(Semaphore::new(
            self.config.max_concurrent_connections.max(1),
        ));
        info!(
            addr = %self.local_addr,
            "lock-free loopback telemetry HTTP/1.1 server listening (/health, /healthz, /readiness, /metrics.json)"
        );

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    info!(addr = %self.local_addr, "shutting down telemetry HTTP/1.1 server");
                    return Ok(());
                }
                accept_result = self.listener.accept() => {
                    let (stream, _peer) = match accept_result {
                        Ok(conn) => conn,
                        Err(error) => {
                            warn!(%error, "telemetry HTTP accept error");
                            continue;
                        }
                    };
                    let Ok(permit) = semaphore.clone().acquire_owned().await else {
                        return Ok(());
                    };
                    let config = Arc::clone(&self.config);
                    let state = Arc::clone(&self.state);
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = tokio::time::timeout(
                            config.connection_timeout,
                            handle_connection(stream, &config, &state),
                        )
                        .await;
                    });
                }
            }
        }
    }
}

/// Spawn the zero-dep loopback HTTP/1.1 telemetry server in the background.
pub fn spawn_telemetry_http_server(
    config: TelemetryHttpConfig,
    state: TelemetryHttpState,
) -> JoinHandle<std::io::Result<()>> {
    tokio::spawn(async move {
        let bind_target = config.bind_socket_string();
        match BoundTelemetryHttpServer::bind(config, state).await {
            Ok(server) => server.serve().await,
            Err(error) => {
                error!(addr = %bind_target, %error, "failed to bind telemetry HTTP server");
                Err(error)
            }
        }
    })
}

enum ParsedRequest {
    Valid { method: String, path: String },
    BadRequest,
    HeaderTooLarge,
}

async fn read_request_head(stream: &mut TcpStream) -> std::io::Result<ParsedRequest> {
    let mut reader = BufReader::new(stream.take((MAX_HEADER_BYTES + 1) as u64));
    let mut request_line = String::new();
    let mut total_bytes = 0usize;

    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(ParsedRequest::BadRequest);
    }
    total_bytes += n;
    if total_bytes > MAX_HEADER_BYTES {
        return Ok(ParsedRequest::HeaderTooLarge);
    }

    // Drain remaining request headers up to the empty line or the 4 KiB cap.
    let mut header_line = String::new();
    loop {
        header_line.clear();
        let read = reader.read_line(&mut header_line).await?;
        if read == 0 {
            break;
        }
        total_bytes += read;
        if total_bytes > MAX_HEADER_BYTES {
            return Ok(ParsedRequest::HeaderTooLarge);
        }
        if header_line == "\r\n" || header_line == "\n" {
            break;
        }
    }

    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(ParsedRequest::BadRequest);
    };
    let Some(target) = parts.next() else {
        return Ok(ParsedRequest::BadRequest);
    };
    let Some(version) = parts.next() else {
        return Ok(ParsedRequest::BadRequest);
    };
    if parts.next().is_some() || (!version.starts_with("HTTP/1.")) {
        return Ok(ParsedRequest::BadRequest);
    }

    let path = target.split('?').next().unwrap_or(target).to_string();
    Ok(ParsedRequest::Valid {
        method: method.to_string(),
        path,
    })
}

struct HttpResponse {
    status_code: u16,
    reason: &'static str,
    extra_headers: &'static [(&'static str, &'static str)],
    body: Vec<u8>,
}

fn json_response(status_code: u16, reason: &'static str, body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status_code,
        reason,
        extra_headers: &[],
        body,
    }
}

fn stage_latency(monitor: &LatencyMonitor, stage: LatencyStage) -> Option<StageLatencyMetrics> {
    monitor
        .get_stage_stats(stage)
        .map(|stats| StageLatencyMetrics {
            count: stats.count,
            mean_us: stats.mean_micros,
            p50_us: stats.p50_micros,
            p95_us: stats.p95_micros,
            p99_us: stats.p99_micros,
        })
}

#[expect(
    clippy::disallowed_methods,
    reason = "HTTP /health endpoint stamps wall-clock response timestamp"
)]
fn build_health_response(state: &TelemetryHttpState) -> HttpResponse {
    let snap = state.telemetry.snapshot();
    let payload = HealthResponse {
        status: "healthy".to_string(),
        service: "hft-live".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        is_running: snap.is_running,
        uptime_seconds: snap.uptime_seconds,
    };
    let body =
        serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"status\":\"healthy\"}".to_vec());
    json_response(200, "OK", body)
}

fn build_readiness_response(
    config: &TelemetryHttpConfig,
    state: &TelemetryHttpState,
) -> HttpResponse {
    let runtime_truth = state.runtime_truth_reader.load();
    let (ready, detail) = state.telemetry.assess_readiness(
        runtime_truth.as_ref(),
        config.readiness_max_utilization,
        config.readiness_max_idle_secs,
        now_micros(),
    );
    let payload = ReadinessResponse {
        status: if ready { "ready" } else { "not_ready" }.to_string(),
        detail,
    };
    let body =
        serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"status\":\"not_ready\"}".to_vec());
    if ready {
        json_response(200, "OK", body)
    } else {
        json_response(503, "Service Unavailable", body)
    }
}

fn build_metrics_response(state: &TelemetryHttpState) -> HttpResponse {
    let snap = state.telemetry.snapshot();
    let runtime_truth = state.runtime_truth_reader.load();
    let monitor = state.latency_monitor.as_ref();
    let payload = MetricsJsonResponse {
        counters: snap.counters,
        selectivity_counters: state.aggregate_selectivity(),
        latency_us: LatencyMetricsSection {
            ingestion: stage_latency(monitor, LatencyStage::Ingestion),
            aggregation: stage_latency(monitor, LatencyStage::Aggregation),
            strategy: stage_latency(monitor, LatencyStage::Strategy),
            risk: stage_latency(monitor, LatencyStage::Risk),
            execution: stage_latency(monitor, LatencyStage::Execution),
            submission: stage_latency(monitor, LatencyStage::Submission),
            end_to_end: stage_latency(monitor, LatencyStage::EndToEnd),
        },
        runtime: RuntimeMetricsSection {
            is_running: snap.is_running,
            trading_mode: snap.trading_mode,
            risk_halted: snap.risk_halted,
            queue_utilization: snap.queue_utilization,
            uptime_seconds: snap.uptime_seconds,
            consumers_count: snap.consumers_count,
            strategies_count: snap.strategies_count,
            execution_clients_count: snap.execution_clients_count,
            reconciliation_complete: runtime_truth.reconciliation_complete,
            reconciliation_healthy: runtime_truth.reconciliation_healthy,
            runtime_truth_observed_at_us: runtime_truth.observed_at_us,
        },
    };
    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    json_response(200, "OK", body)
}

async fn write_http_response(
    stream: &mut TcpStream,
    response: &HttpResponse,
    head_only: bool,
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status_code,
        response.reason,
        response.body.len(),
    );
    for (name, value) in response.extra_headers {
        header.push_str(name);
        header.push_str(": ");
        header.push_str(value);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");

    stream.write_all(header.as_bytes()).await?;
    if !head_only && !response.body.is_empty() {
        stream.write_all(&response.body).await?;
    }
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    config: &TelemetryHttpConfig,
    state: &TelemetryHttpState,
) -> std::io::Result<()> {
    let parsed = read_request_head(&mut stream).await?;
    let drain_tail = matches!(parsed, ParsedRequest::HeaderTooLarge);
    let (response, head_only) = match parsed {
        ParsedRequest::BadRequest => (
            json_response(400, "Bad Request", br#"{"error":"bad_request"}"#.to_vec()),
            false,
        ),
        ParsedRequest::HeaderTooLarge => (
            json_response(
                431,
                "Request Header Fields Too Large",
                br#"{"error":"header_too_large"}"#.to_vec(),
            ),
            false,
        ),
        ParsedRequest::Valid { method, path } => {
            let head_only = match method.as_str() {
                "GET" => false,
                "HEAD" => true,
                _ => {
                    let resp = HttpResponse {
                        status_code: 405,
                        reason: "Method Not Allowed",
                        extra_headers: &[("Allow", "GET, HEAD")],
                        body: br#"{"error":"method_not_allowed"}"#.to_vec(),
                    };
                    return write_http_response(&mut stream, &resp, false).await;
                }
            };
            let resp = match path.as_str() {
                "/health" | "/healthz" => build_health_response(state),
                "/readiness" => build_readiness_response(config, state),
                "/metrics.json" => build_metrics_response(state),
                _ => json_response(404, "Not Found", br#"{"error":"not_found"}"#.to_vec()),
            };
            (resp, head_only)
        }
    };
    write_http_response(&mut stream, &response, head_only).await?;
    if drain_tail {
        // Drain a small bounded remainder so closing the socket emits FIN instead of RST.
        let mut scratch = [0_u8; 1024];
        let mut drained = 0usize;
        while drained < MAX_HEADER_BYTES {
            match tokio::time::timeout(Duration::from_millis(25), stream.read(&mut scratch)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => drained += n,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::{Engine, EngineConfig};
    use snapshot::SnapshotContainer;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    use tokio::sync::Mutex;

    async fn send_raw_http(addr: SocketAddr, request: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write HTTP request");
        stream.flush().await.expect("flush request");

        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .expect("read HTTP response");
        let text = String::from_utf8(buf).expect("utf-8 response");
        let (head, body) = text
            .split_once("\r\n\r\n")
            .expect("HTTP response header/body split");
        let status_line = head.lines().next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");
        (status, head.to_string(), body.to_string())
    }

    #[test]
    fn default_telemetry_http_config_binds_loopback_9090() {
        let config = TelemetryHttpConfig::default();
        assert_eq!(config.bind_address, "127.0.0.1");
        assert_eq!(config.port, 9090);
        assert_eq!(config.readiness_max_idle_secs, 5);
        assert!((config.readiness_max_utilization - 0.9).abs() < 1e-9);
    }

    #[tokio::test]
    async fn all_endpoints_respond_lock_free_under_100ms_while_engine_mutex_is_held() {
        let engine = Engine::new(EngineConfig::default());
        let telemetry = engine.telemetry();
        let latency_monitor = engine.latency_monitor_arc();
        let truth_container = SnapshotContainer::new(RuntimeTruthStatus {
            reconciliation_complete: true,
            reconciliation_healthy: true,
            observed_at_us: now_micros(),
            account_id: None,
        });
        let runtime_truth_reader = truth_container.reader();

        // Populate counters, selectivity, and latency samples before locking Engine.
        telemetry.note_activity(now_micros());
        telemetry
            .counters
            .orders_submitted
            .fetch_add(7, Ordering::Relaxed);
        telemetry
            .counters
            .feed_stale_transitions
            .fetch_add(2, Ordering::Relaxed);
        telemetry
            .counters
            .feed_crossed_transitions
            .fetch_add(3, Ordering::Relaxed);
        telemetry
            .counters
            .feed_gapped_transitions
            .fetch_add(4, Ordering::Relaxed);
        telemetry
            .counters
            .feed_cancel_all_triggers
            .fetch_add(5, Ordering::Relaxed);
        telemetry
            .counters
            .cancel_rejected_count
            .fetch_add(6, Ordering::Relaxed);
        telemetry
            .counters
            .pending_fill_transitions
            .fetch_add(2, Ordering::Relaxed);
        telemetry
            .counters
            .expected_reject_cooldowns
            .fetch_add(3, Ordering::Relaxed);
        telemetry
            .counters
            .fatal_reject_halts
            .fetch_add(1, Ordering::Relaxed);
        telemetry
            .selectivity
            .post_only_reject_count
            .fetch_add(3, Ordering::Relaxed);
        telemetry
            .selectivity
            .cancel_race_fill_count
            .fetch_add(1, Ordering::Relaxed);
        telemetry
            .selectivity
            .partial_fill_count
            .fetch_add(4, Ordering::Relaxed);
        telemetry
            .selectivity
            .burst_latency_applied_count
            .fetch_add(2, Ordering::Relaxed);
        telemetry
            .selectivity
            .missed_touch_queue_count
            .fetch_add(5, Ordering::Relaxed);
        latency_monitor.record_latency(LatencyStage::EndToEnd, 120);
        latency_monitor.record_latency(LatencyStage::EndToEnd, 240);

        let engine_arc = Arc::new(Mutex::new(engine));
        let server = BoundTelemetryHttpServer::bind(
            TelemetryHttpConfig::loopback(0),
            TelemetryHttpState::new(
                Arc::clone(&telemetry),
                Arc::clone(&latency_monitor),
                Arc::clone(&runtime_truth_reader),
            ),
        )
        .await
        .expect("bind ephemeral loopback server");
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle = tokio::spawn(server.serve_with_shutdown(shutdown_rx));

        // Hold Mutex<Engine> across ALL concurrent HTTP probes!
        let _guard = engine_arc.lock().await;
        let started = Instant::now();
        let (r_health, r_healthz, r_ready, r_metrics) = tokio::join!(
            send_raw_http(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            send_raw_http(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            send_raw_http(addr, "GET /readiness HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            send_raw_http(
                addr,
                "GET /metrics.json HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ),
        );
        let elapsed = started.elapsed();
        drop(_guard);

        assert!(
            elapsed < Duration::from_millis(100),
            "lock-free HTTP endpoints took {elapsed:?} while Mutex<Engine> was held"
        );

        assert_eq!(r_health.0, 200);
        let health_json: serde_json::Value = serde_json::from_str(&r_health.2).unwrap();
        assert_eq!(health_json["status"], "healthy");
        assert_eq!(health_json["service"], "hft-live");

        assert_eq!(r_healthz.0, 200);
        let healthz_json: serde_json::Value = serde_json::from_str(&r_healthz.2).unwrap();
        assert_eq!(healthz_json["status"], "healthy");

        assert_eq!(r_ready.0, 200);
        let ready_json: serde_json::Value = serde_json::from_str(&r_ready.2).unwrap();
        assert_eq!(ready_json["status"], "ready");

        assert_eq!(r_metrics.0, 200);
        let metrics_json: MetricsJsonResponse = serde_json::from_str(&r_metrics.2).unwrap();
        assert_eq!(metrics_json.counters.orders_submitted, 7);
        assert_eq!(metrics_json.counters.feed_stale_transitions, 2);
        assert_eq!(metrics_json.counters.feed_crossed_transitions, 3);
        assert_eq!(metrics_json.counters.feed_gapped_transitions, 4);
        assert_eq!(metrics_json.counters.feed_cancel_all_triggers, 5);
        assert_eq!(metrics_json.counters.cancel_rejected_count, 6);
        assert_eq!(metrics_json.counters.pending_fill_transitions, 2);
        assert_eq!(metrics_json.counters.expected_reject_cooldowns, 3);
        assert_eq!(metrics_json.counters.fatal_reject_halts, 1);
        assert_eq!(metrics_json.selectivity_counters.post_only_reject_count, 3);
        assert_eq!(metrics_json.selectivity_counters.cancel_race_fill_count, 1);
        assert_eq!(metrics_json.selectivity_counters.partial_fill_count, 4);
        assert_eq!(
            metrics_json
                .selectivity_counters
                .burst_latency_applied_count,
            2
        );
        assert_eq!(
            metrics_json.selectivity_counters.missed_touch_queue_count,
            5
        );
        assert_eq!(
            metrics_json.latency_us.end_to_end.as_ref().unwrap().count,
            2
        );

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn server_enforces_fail_closed_readiness_and_readonly_http_guards() {
        let engine = Engine::new(EngineConfig::default());
        let telemetry = engine.telemetry();
        let latency_monitor = engine.latency_monitor_arc();
        let runtime_truth_reader = engine.runtime_truth_reader();

        // Default RuntimeTruthStatus has observed_at_us = 0 -> fail-closed 503 on /readiness,
        // while /health remains 200 OK.
        telemetry.set_trading_mode(TradingMode::Paused);
        telemetry
            .counters
            .data_integrity_gaps
            .fetch_add(1, Ordering::Relaxed);

        let server = BoundTelemetryHttpServer::bind(
            TelemetryHttpConfig::loopback(0),
            TelemetryHttpState::new(telemetry, latency_monitor, runtime_truth_reader),
        )
        .await
        .expect("bind server");
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle = tokio::spawn(server.serve_with_shutdown(shutdown_rx));

        let (health_status, _, _) =
            send_raw_http(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(health_status, 200);

        let (head_status, head_headers, head_body) =
            send_raw_http(addr, "HEAD /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(head_status, 200);
        assert!(head_headers.contains("Content-Length:"));
        assert!(head_body.is_empty());

        let (ready_status, _, ready_body) =
            send_raw_http(addr, "GET /readiness HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(ready_status, 503);
        let ready_json: ReadinessResponse = serde_json::from_str(&ready_body).unwrap();
        assert_eq!(ready_json.status, "not_ready");
        assert!(ready_json.detail.risk_halted);
        assert_eq!(ready_json.detail.data_integrity_gaps, 1);

        let (post_status, post_headers, _) =
            send_raw_http(addr, "POST /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(post_status, 405);
        assert!(post_headers.contains("Allow: GET, HEAD"));

        let (not_found_status, _, _) =
            send_raw_http(addr, "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(not_found_status, 404);

        let oversized = format!(
            "GET /health HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES + 64)
        );
        let (too_large_status, _, _) = send_raw_http(addr, &oversized).await;
        assert_eq!(too_large_status, 431);

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap().unwrap();
    }
}
