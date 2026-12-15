//! HFT 真盤交易應用
//!
//! 特性開關示例：
//! - cargo run --features="bybit-data,binance-data,gbdt-wick-strategy"
//! - cargo run --features="full"  # 開啟所有特性

#![forbid(unsafe_code)]

#[cfg(all(feature = "mimalloc", target_os = "linux"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod helpers;
mod startup;

use startup::{append_activation_feedback, open_feedback_log, prepare_startup};

use clap::{Parser, ValueEnum};
use hft_live::deployment_envelope::resolve_sentinel_drawdown_thresholds;
use hft_live::runtime_attribution::RuntimeAttributionObserver;
use hft_live::structured_log::{AsyncFeedbackLog, StructuredEventLogWriter};
use hft_live::telemetry_http::TelemetryHttpState;
use runtime::{InitialTradingMode, SystemConfig};
use tracing::info;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliInitialTradingMode {
    Paused,
    Normal,
}

impl From<CliInitialTradingMode> for InitialTradingMode {
    fn from(mode: CliInitialTradingMode) -> Self {
        match mode {
            CliInitialTradingMode::Paused => Self::Paused,
            CliInitialTradingMode::Normal => Self::Normal,
        }
    }
}

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// 配置檔案路徑
    /// Production starts from a v2 quotes-only configuration.
    #[arg(short, long, default_value = "config/prod/system.yaml")]
    config: String,

    /// 啟動後自動退出的毫秒數（用於CI/sandbox）
    #[arg(long)]
    exit_after_ms: Option<u64>,

    /// 僅行情（不啟動執行端、不連私有WS、不下單）
    #[arg(long)]
    quotes_only: bool,

    /// Print deterministic runtime/risk hashes and exit without starting the system.
    #[arg(long)]
    deployment_hashes_only: bool,

    /// Signed deployment envelope produced by alpha-harness.
    #[arg(long)]
    deployment_envelope: Option<std::path::PathBuf>,

    /// Content-addressed RuntimeBundle referenced by the deployment envelope.
    #[arg(long, requires = "deployment_envelope")]
    strategy_bundle: Option<std::path::PathBuf>,

    /// Runtime-owned deployment policy document.
    #[arg(long, requires = "deployment_envelope")]
    deployment_policy: Option<std::path::PathBuf>,

    /// Runtime-owned JSON map of key id to Ed25519 public key hex.
    #[arg(long, requires = "deployment_envelope")]
    deployment_trusted_keys: Option<std::path::PathBuf>,

    /// Runtime-owned durable nonce ledger.
    #[arg(long, requires = "deployment_envelope")]
    deployment_nonce_ledger: Option<std::path::PathBuf>,

    /// Runtime-owned append-only deployment audit log.
    #[arg(long, requires = "deployment_envelope")]
    deployment_audit_log: Option<std::path::PathBuf>,

    /// Runtime-owned append-only paper/shadow/live attribution log.
    #[arg(long, requires = "deployment_envelope")]
    deployment_feedback_log: Option<std::path::PathBuf>,

    /// Runtime-owned Ed25519 private key used only to sign attribution records.
    #[arg(long, requires = "deployment_envelope")]
    deployment_feedback_signing_key: Option<std::path::PathBuf>,

    /// Public identifier for the runtime attribution signing key.
    #[arg(long, requires = "deployment_envelope")]
    deployment_feedback_key_id: Option<String>,

    /// Lock-free telemetry HTTP/1.1 server port (/health, /healthz, /readiness, /metrics.json)
    #[arg(long, default_value = "9090")]
    metrics_port: u16,

    /// Telemetry HTTP/1.1 server bind address (defaults to HFT_METRICS_BIND or 127.0.0.1)
    #[arg(long)]
    metrics_bind: Option<String>,

    /// Optional append-only NDJSON path for wait-free SPSC cold execution telemetry records
    #[arg(long)]
    telemetry_event_log: Option<std::path::PathBuf>,

    /// 靜態分片：當前分片索引 (0-based)
    #[arg(long)]
    shard_index: Option<u32>,

    /// 靜態分片：總分片數量
    #[arg(long)]
    shard_count: Option<u32>,

    /// 靜態分片：使用自定義分片策略 (symbol-hash, venue-round-robin, hybrid)
    #[arg(long, default_value = "symbol-hash")]
    shard_strategy: String,

    /// 啟用 Sentinel 自動化風控
    #[arg(long, default_value_t = true)]
    sentinel_enable: bool,
    /// Sentinel 檢查間隔（毫秒）
    #[arg(long, default_value_t = 100)]
    sentinel_interval_ms: u64,
    /// Sentinel 延遲警告閾值（微秒）
    #[arg(long, default_value_t = 15000)]
    sentinel_latency_warn_us: u64,
    /// Sentinel 回撤停止閾值（百分比；未顯式傳入時，簽名部署沿用生效 risk.max_drawdown_pct，否則默認 5.0）
    #[arg(long)]
    sentinel_drawdown_stop_pct: Option<f64>,

    /// Initial trading mode after startup reconciliation (`paused` or `normal`).
    /// Defaults to `normal` for Paper/Shadow and `paused` for `StartLiveSmall`/Live runs.
    #[arg(long, value_enum)]
    initial_trading_mode: Option<CliInitialTradingMode>,

    /// gRPC 控制服務端口（啟用 grpc feature 時生效）
    #[cfg(feature = "grpc")]
    #[arg(long, default_value = "9092")]
    grpc_port: u16,
}

#[cfg(feature = "tls-aws-lc")]
fn install_default_tls_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[tokio::main]
#[expect(
    clippy::disallowed_methods,
    reason = "live binary startup and audit lifecycle boundary reads wall clock"
)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "tls-aws-lc")]
    install_default_tls_provider();
    let args = Args::parse();
    if !args.deployment_hashes_only {
        tracing_subscriber::fmt().with_env_filter("info").init();
    }

    info!("啟動 HFT 真盤交易系統");
    info!("配置檔案: {}", args.config);

    // Quotes-only 模式：透過環境變量關閉執行端
    if args.quotes_only {
        std::env::set_var("HFT_QUOTES_ONLY", "1");
        info!("已啟用 quotes-only 模式（不下單）");
    }

    // 展示可用的適配器
    show_available_adapters();

    let Some((builder, mut activation)) = prepare_startup(&args)? else {
        return Ok(());
    };
    let market_stale_us = builder.config().engine.stale_us;
    let builder = match builder.auto_register_adapters_strict() {
        Ok(builder) => builder,
        Err(error) => {
            if let Some(deployment) = activation.as_mut() {
                deployment
                    .reservation
                    .record_startup_failed(chrono::Utc::now(), error.to_string())?;
            }
            return Err(error.into());
        }
    };
    if let Some(deployment) = activation.as_mut() {
        deployment
            .reservation
            .commit_configuration(chrono::Utc::now())?;
    }
    let mut system = builder.build();
    let structured_telemetry_writer = if let Some(path) = args.telemetry_event_log.as_ref() {
        let (producer, writer) = StructuredEventLogWriter::spawn(path, system.telemetry())?;
        system
            .engine
            .lock()
            .await
            .set_telemetry_event_producer(producer);
        info!(
            path = %path.display(),
            "structured SPSC cold telemetry event log enabled"
        );
        Some(writer)
    } else {
        None
    };
    let attribution_observer = if let Some(deployment) = activation.as_ref() {
        let feedback_log = AsyncFeedbackLog::spawn(open_feedback_log(&args)?)?;
        let (receiver, market_reader, account_reader, runtime_truth_reader) = {
            let engine = system.engine.lock().await;
            (
                engine.subscribe_execution_events(),
                engine.market_reader(),
                engine.account_reader(),
                engine.runtime_truth_reader(),
            )
        };
        Some(RuntimeAttributionObserver::new(
            receiver,
            market_reader,
            account_reader,
            runtime_truth_reader,
            deployment.request.clone(),
            feedback_log,
            market_stale_us,
        ))
    } else {
        None
    };

    let cold_rt = build_cold_control_runtime()?;
    let cold_handle = cold_rt.handle().clone();

    #[cfg(feature = "grpc")]
    let prepared_grpc =
        if !system.config.quotes_only || std::env::var_os("HFT_GRPC_AUTH_TOKEN").is_some() {
            match cold_handle
                .spawn(helpers::prepare_grpc_server(args.grpc_port))
                .await
                .map_err(|error| {
                    anyhow::anyhow!("cold control runtime failed to prepare gRPC: {error}")
                })? {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    if let Some(deployment) = activation.as_mut() {
                        deployment
                            .reservation
                            .record_startup_failed(chrono::Utc::now(), error.to_string())?;
                    }
                    shutdown_cold_control_runtime(cold_rt).await;
                    return Err(error.into());
                }
            }
        } else {
            None
        };

    // 啟動系統
    if let Err(error) = system.start().await {
        if let Some(deployment) = activation.as_mut() {
            deployment
                .reservation
                .record_startup_failed(chrono::Utc::now(), error.to_string())?;
        }
        let _ = system.stop().await;
        shutdown_cold_control_runtime(cold_rt).await;
        return Err(error);
    }
    #[cfg(feature = "grpc")]
    let grpc_handle = prepared_grpc.map(|prepared| {
        let _cold = cold_handle.enter();
        prepared.start(system.execution_control_handle())
    });
    if let Some(deployment) = activation.as_mut() {
        if let Err(error) = append_activation_feedback(&args, &deployment.request) {
            let _ = deployment.reservation.record_startup_failed(
                chrono::Utc::now(),
                format!("activation feedback failed: {error}"),
            );
            let _ = system.execution_control_handle().emergency_stop(true).await;
            let _ = system.stop().await;
            #[cfg(feature = "grpc")]
            if let Some(handle) = grpc_handle {
                handle.abort();
                let _ = handle.await;
            }
            shutdown_cold_control_runtime(cold_rt).await;
            return Err(error.into());
        }
        if let Err(error) = deployment.reservation.record_activated(chrono::Utc::now()) {
            let _ = system.execution_control_handle().emergency_stop(true).await;
            let _ = system.stop().await;
            #[cfg(feature = "grpc")]
            if let Some(handle) = grpc_handle {
                handle.abort();
                let _ = handle.await;
            }
            shutdown_cold_control_runtime(cold_rt).await;
            return Err(error.into());
        }
    }
    let (attribution_shutdown, mut attribution_handle) =
        if let Some(observer) = attribution_observer {
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            (
                Some(shutdown_tx),
                Some(cold_handle.spawn(observer.run(shutdown_rx))),
            )
        } else {
            (None, None)
        };

    info!("系統正在運行...");

    // 啟動無鎖 Sentinel 風控 worker（運行於隔離冷控制面 runtime，不與熱交易線程爭搶核心）
    let sentinel_handle = if args.sentinel_enable {
        let sentinel_config =
            build_sentinel_worker_config(&args, &system.config, activation.is_some());
        let sentinel_sources = helpers::SentinelTelemetrySources {
            telemetry: system.telemetry(),
            latency_monitor: system.latency_monitor(),
            account_reader: system.account_reader(),
        };
        let _cold = cold_handle.enter();
        Some(helpers::spawn_sentinel_worker(
            system.execution_control_handle(),
            sentinel_sources,
            sentinel_config,
        ))
    } else {
        None
    };

    // 啟動無鎖遙測 HTTP/1.1 服務器（運行於隔離冷控制面 runtime，預設綁定 127.0.0.1:9090）
    let telemetry_http_state = TelemetryHttpState::new(
        system.telemetry(),
        system.latency_monitor(),
        system.runtime_truth_reader(),
    )
    .with_extra_selectivity(system.selectivity_telemetry().to_vec());
    let metrics_bind = helpers::resolve_metrics_bind_address(args.metrics_bind.as_deref());
    let metrics_handle = {
        let _cold = cold_handle.enter();
        helpers::spawn_metrics_server(telemetry_http_state, metrics_bind, args.metrics_port)
    };

    // 保持運行直到收到停止信號、到達自動退出時間或歸因 observer 退出。
    let shutdown_signal = async {
        if let Some(ms) = args.exit_after_ms {
            tokio::select! {
                signal = tokio::signal::ctrl_c() => signal,
                _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => Ok(()),
            }
        } else {
            tokio::signal::ctrl_c().await
        }
    };
    tokio::pin!(shutdown_signal);
    let attribution_result = if let Some(handle) = attribution_handle.as_mut() {
        tokio::select! {
            result = handle => Some(result),
            signal = &mut shutdown_signal => {
                signal?;
                None
            }
        }
    } else {
        shutdown_signal.await?;
        None
    };
    info!("收到停止信號，正在關閉系統...");

    // Keep attribution alive while the runtime cancels and reconciles outstanding orders.
    let stop_result = system.stop().await;
    if let Some(handle) = sentinel_handle {
        handle.abort();
        let _ = handle.await;
    }
    metrics_handle.abort();
    let _ = metrics_handle.await;
    #[cfg(feature = "grpc")]
    if let Some(handle) = grpc_handle {
        handle.abort();
        let _ = handle.await;
    }

    let attribution_result = if attribution_result.is_some() {
        attribution_result.map(|result| (false, result))
    } else if let Some(handle) = attribution_handle.take() {
        if let Some(shutdown) = attribution_shutdown {
            let _ = shutdown.send(());
        }
        Some((true, handle.await))
    } else {
        None
    };

    shutdown_cold_control_runtime(cold_rt).await;
    stop_result?;

    if let Some(writer) = structured_telemetry_writer {
        writer.flush_and_shutdown().await?;
    }

    if let Some((expected_shutdown, result)) = attribution_result {
        match (expected_shutdown, result) {
            (true, Ok(Ok(()))) => {}
            (false, Ok(Ok(()))) => {
                return Err(
                    anyhow::anyhow!("runtime attribution observer exited unexpectedly").into(),
                )
            }
            (_, Ok(Err(error))) => {
                return Err(anyhow::anyhow!("runtime attribution observer failed: {error}").into())
            }
            (_, Err(error)) => {
                return Err(
                    anyhow::anyhow!("runtime attribution observer task failed: {error}").into(),
                )
            }
        }
    }

    Ok(())
}

fn build_cold_control_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("hft-control")
        .enable_all()
        .build()
}

async fn shutdown_cold_control_runtime(cold_rt: tokio::runtime::Runtime) {
    let _ = tokio::task::spawn_blocking(move || {
        cold_rt.shutdown_timeout(std::time::Duration::from_secs(2));
    })
    .await;
}

fn build_sentinel_worker_config(
    args: &Args,
    system_config: &SystemConfig,
    has_signed_activation: bool,
) -> helpers::SentinelWorkerConfig {
    let drawdown = resolve_sentinel_drawdown_thresholds(
        system_config,
        has_signed_activation,
        args.sentinel_drawdown_stop_pct,
    );
    helpers::SentinelWorkerConfig {
        check_interval_ms: args.sentinel_interval_ms,
        latency_warn_us: args.sentinel_latency_warn_us,
        latency_degrade_us: args.sentinel_latency_warn_us * 2,
        drawdown_warn_pct: drawdown.warn_pct,
        drawdown_degrade_pct: drawdown.degrade_pct,
        drawdown_stop_pct: drawdown.stop_pct,
        drawdown_emergency_pct: drawdown.emergency_pct,
    }
}

fn show_available_adapters() {
    info!("構建包含的功能:");
    for (name, included) in [
        ("Bitget 行情", cfg!(feature = "bitget-data")),
        ("Bitget 執行適配器", cfg!(feature = "bitget-execution")),
        ("Binance 行情", cfg!(feature = "binance-data")),
        ("Binance 執行適配器", cfg!(feature = "binance-execution")),
        (
            "Binance Prediction 行情",
            cfg!(feature = "binance-prediction-data"),
        ),
        (
            "Binance Prediction 執行適配器",
            cfg!(feature = "binance-prediction-execution"),
        ),
        ("Bybit 行情", cfg!(feature = "bybit-data")),
        ("Bybit 執行適配器", cfg!(feature = "bybit-execution")),
        ("Polymarket 行情", cfg!(feature = "polymarket-data")),
        (
            "Polymarket 執行適配器",
            cfg!(feature = "polymarket-execution"),
        ),
    ] {
        if included {
            info!("  ✓ {name}");
        }
    }

    info!("  ✓ 無鎖遙測 HTTP (/health, /healthz, /readiness, /metrics.json)");

    #[cfg(feature = "clickhouse")]
    info!("  ✓ ClickHouse 存儲");

    #[cfg(feature = "redis")]
    info!("  ✓ Redis 快取");
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
