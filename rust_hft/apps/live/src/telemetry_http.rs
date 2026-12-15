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
    EngineTelemetry, FillMarkoutSnapshot, HotCountersSnapshot, ReadinessDetail,
    SelectivityCountersAtomic, SelectivityCountersSnapshot,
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
    pub p999_us: u64,
    pub max_us: u64,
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
    pub intent_to_response: Option<StageLatencyMetrics>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_markouts_bps: Option<FillMarkoutSnapshot>,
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
            p999_us: stats.p999_micros,
            max_us: stats.max_micros,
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
        fill_markouts_bps: snap.fill_markouts_bps,
        latency_us: LatencyMetricsSection {
            ingestion: stage_latency(monitor, LatencyStage::Ingestion),
            aggregation: stage_latency(monitor, LatencyStage::Aggregation),
            strategy: stage_latency(monitor, LatencyStage::Strategy),
            risk: stage_latency(monitor, LatencyStage::Risk),
            execution: stage_latency(monitor, LatencyStage::Execution),
            submission: stage_latency(monitor, LatencyStage::Submission),
            end_to_end: stage_latency(monitor, LatencyStage::EndToEnd),
            intent_to_response: stage_latency(monitor, LatencyStage::IntentToResponse),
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
#[path = "telemetry_http_tests.rs"]
mod tests;
