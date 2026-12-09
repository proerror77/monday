//! HFT 真盤交易應用
//!
//! 特性開關示例：
//! - cargo run --features="bybit-data,binance-data,gbdt-wick-strategy"
//! - cargo run --features="full"  # 開啟所有特性

#![forbid(unsafe_code)]

mod helpers;

use clap::{Parser, ValueEnum};
use governance::attribution::{
    AttributionKind, AttributionMode, AttributionOutcome, RuntimeAttributionEvent,
};
use governance::runtime_bundle::RuntimeBundle;
use governance::SignedDeploymentEnvelope;
use hft_live::deployment_envelope::{
    decode_trusted_keys, resolve_initial_trading_mode, resolve_sentinel_drawdown_thresholds,
    ActivationRequest, DeploymentIntake, DeploymentReservation, RuntimeAuditLog,
    RuntimeFeedbackLog, RuntimeNonceLedger, RuntimePolicyDocument, SystemConfigActivationAdapter,
};
use hft_live::runtime_attribution::RuntimeAttributionObserver;
use hft_live::structured_log::{AsyncFeedbackLog, StructuredEventLogWriter};
use hft_live::telemetry_http::TelemetryHttpState;
use runtime::{InitialTradingMode, ShardConfig, ShardStrategy, SystemBuilder, SystemConfig};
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

#[tokio::main]
#[expect(
    clippy::disallowed_methods,
    reason = "live binary startup and audit lifecycle boundary reads wall clock"
)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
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

    let builder = SystemBuilder::from_yaml(&args.config)
        .map_err(|error| anyhow::anyhow!("runtime configuration is required: {error}"))?;
    info!("成功載入配置檔案: {}", args.config);
    let mut cfg = builder.config().clone();
    let (runtime_config_hash, risk_policy_hash) = deployment_hashes(&cfg)?;
    if args.deployment_hashes_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "runtime_config_hash": runtime_config_hash,
                "risk_policy_hash": risk_policy_hash,
            }))?
        );
        return Ok(());
    }
    let mut activation =
        apply_deployment_if_present(&args, &mut cfg, runtime_config_hash, risk_policy_hash)?;
    if let Some(deployment) = &activation {
        info!(
            deployment_id = deployment.request.deployment_id,
            mode = ?deployment.request.mode,
            "verified deployment applied to runtime startup config"
        );
    }
    validate_startup_authority(&cfg, activation.is_some())?;
    info!(
        queue_capacity = cfg.engine.queue_capacity,
        stale_us = cfg.engine.stale_us,
        top_n = cfg.engine.top_n,
        "Engine 配置已載入"
    );
    let market_stale_us = cfg.engine.stale_us;
    let initial_trading_mode = resolve_initial_trading_mode(
        args.initial_trading_mode.map(Into::into),
        activation.as_ref().map(|a| a.request.mode),
        &cfg,
    );
    info!(
        ?initial_trading_mode,
        "resolved initial post-reconciliation trading mode"
    );
    let builder = SystemBuilder::new(cfg).with_initial_trading_mode(initial_trading_mode);
    let builder = if let (Some(shard_index), Some(shard_count)) =
        (args.shard_index, args.shard_count)
    {
        let strategy = ShardStrategy::from(args.shard_strategy.as_str());
        builder.with_sharding(ShardConfig::new(shard_index, shard_count, strategy))
    } else if args.shard_index.is_some() || args.shard_count.is_some() {
        return Err(
            anyhow::anyhow!("--shard-index and --shard-count must be supplied together").into(),
        );
    } else {
        builder
    };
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

    #[cfg(feature = "grpc")]
    let prepared_grpc =
        if !system.config.quotes_only || std::env::var_os("HFT_GRPC_AUTH_TOKEN").is_some() {
            match helpers::prepare_grpc_server(args.grpc_port).await {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    if let Some(deployment) = activation.as_mut() {
                        deployment
                            .reservation
                            .record_startup_failed(chrono::Utc::now(), error.to_string())?;
                    }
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
        return Err(error);
    }
    #[cfg(feature = "grpc")]
    let grpc_handle =
        prepared_grpc.map(|prepared| prepared.start(system.execution_control_handle()));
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
            return Err(error.into());
        }
    }
    let (attribution_shutdown, mut attribution_handle) =
        if let Some(observer) = attribution_observer {
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            (
                Some(shutdown_tx),
                Some(tokio::spawn(observer.run(shutdown_rx))),
            )
        } else {
            (None, None)
        };

    info!("系統正在運行...");

    // 啟動無鎖 Sentinel 風控 worker（默認啟用）
    let _sentinel_handle = if args.sentinel_enable {
        let sentinel_config =
            build_sentinel_worker_config(&args, &system.config, activation.is_some());
        let sentinel_sources = helpers::SentinelTelemetrySources {
            telemetry: system.telemetry(),
            latency_monitor: system.latency_monitor(),
            account_reader: system.account_reader(),
        };
        Some(helpers::spawn_sentinel_worker(
            system.execution_control_handle(),
            sentinel_sources,
            sentinel_config,
        ))
    } else {
        None
    };

    // 啟動無鎖遙測 HTTP/1.1 服務器（無條件啟用，預設綁定 127.0.0.1:9090）
    let telemetry_http_state = TelemetryHttpState::new(
        system.telemetry(),
        system.latency_monitor(),
        system.runtime_truth_reader(),
    )
    .with_extra_selectivity(system.selectivity_telemetry().to_vec());
    let metrics_bind = helpers::resolve_metrics_bind_address(args.metrics_bind.as_deref());
    let _metrics_handle =
        helpers::spawn_metrics_server(telemetry_http_state, metrics_bind, args.metrics_port);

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

fn deployment_hashes(config: &SystemConfig) -> anyhow::Result<(String, String)> {
    use sha2::{Digest, Sha256};

    let hashable = config.redacted_for_hash();
    let runtime = serde_json::to_vec(&serde_json::to_value(&hashable)?)?;
    let risk = serde_json::to_vec(&serde_json::to_value(&config.risk)?)?;
    Ok((
        hex::encode(Sha256::digest(runtime)),
        hex::encode(Sha256::digest(risk)),
    ))
}

fn validate_startup_authority(
    config: &SystemConfig,
    has_signed_activation: bool,
) -> anyhow::Result<()> {
    // A venue-authenticated process with no strategies is an operator control session: it can
    // inspect and cancel orders, but there is no producer for a new OrderIntent. Any configured
    // strategy remains deployment-governed, including Paper and Shadow modes.
    if !has_signed_activation && !config.strategies.is_empty() {
        anyhow::bail!("strategy-capable hft-live startup requires a signed deployment envelope");
    }
    if !config.quotes_only
        && config
            .venues
            .iter()
            .any(|venue| venue.venue_type == runtime::VenueType::Polymarket)
        && !cfg!(feature = "grpc")
    {
        anyhow::bail!(
            "Polymarket execution startup requires the 'grpc' operator control-plane feature"
        );
    }
    Ok(())
}

struct PreparedDeployment {
    request: ActivationRequest,
    reservation: DeploymentReservation,
}

fn apply_deployment_if_present(
    args: &Args,
    config: &mut SystemConfig,
    runtime_config_hash: String,
    risk_policy_hash: String,
) -> anyhow::Result<Option<PreparedDeployment>> {
    let Some(envelope_path) = args.deployment_envelope.as_ref() else {
        return Ok(None);
    };
    let bundle_path = required_path(&args.strategy_bundle, "--strategy-bundle")?;
    let policy_path = required_path(&args.deployment_policy, "--deployment-policy")?;
    let trusted_keys_path =
        required_path(&args.deployment_trusted_keys, "--deployment-trusted-keys")?;
    let nonce_path = required_path(&args.deployment_nonce_ledger, "--deployment-nonce-ledger")?;
    let audit_path = required_path(&args.deployment_audit_log, "--deployment-audit-log")?;
    open_feedback_log(args)?;
    let signed: SignedDeploymentEnvelope = read_json(envelope_path)?;
    let bundle: RuntimeBundle = read_json(bundle_path)?;
    let policy_document: RuntimePolicyDocument = read_json(policy_path)?;
    let trusted_keys = decode_trusted_keys(read_json(trusted_keys_path)?)?;
    let policy = policy_document.bind(runtime_config_hash, risk_policy_hash);
    let ledger = RuntimeNonceLedger::open(nonce_path)?;
    let audit = RuntimeAuditLog::open(audit_path)?;
    let mut adapter = SystemConfigActivationAdapter::new(config, bundle.clone(), bundle_path);
    let observed_at = {
        #[expect(
            clippy::disallowed_methods,
            reason = "live deployment intake boundary stamps wall-clock activation time"
        )]
        chrono::Utc::now()
    };
    let (request, reservation) = DeploymentIntake::new(
        &trusted_keys,
        &policy,
        policy_document.runtime_paused,
        ledger,
        audit,
        &mut adapter,
    )
    .prepare(&signed, observed_at)?;
    Ok(Some(PreparedDeployment {
        request,
        reservation,
    }))
}

fn append_activation_feedback(args: &Args, request: &ActivationRequest) -> anyhow::Result<()> {
    let observed_at = {
        #[expect(
            clippy::disallowed_methods,
            reason = "live deployment intake boundary stamps wall-clock activation time"
        )]
        chrono::Utc::now()
    };
    open_feedback_log(args)?.append(&RuntimeAttributionEvent {
        event_id: format!("activation:{}", request.deployment_id),
        deployment_id: request.deployment_id.clone(),
        asset_revision_id: request.asset_revision_id.clone(),
        mission_id: None,
        mode: match request.mode {
            hft_live::deployment_envelope::ActivationMode::Paper => AttributionMode::Paper,
            hft_live::deployment_envelope::ActivationMode::Shadow => AttributionMode::Shadow,
            hft_live::deployment_envelope::ActivationMode::LiveSmall => AttributionMode::LiveSmall,
        },
        outcome: AttributionOutcome::Activated,
        kind: AttributionKind::Activation,
        strategy_id: None,
        order_id: None,
        account_id: Some(request.account_id.clone()),
        venue: Some(request.venue.clone()),
        symbol: None,
        metrics: std::collections::BTreeMap::from([(
            "sealed_execution_cost_coverage_required".to_string(),
            if request.cex_execution_costs.is_some() {
                1.0
            } else {
                0.0
            },
        )]),
        reason: None,
        observed_at,
    })?;
    Ok(())
}

fn open_feedback_log(args: &Args) -> anyhow::Result<RuntimeFeedbackLog> {
    let feedback_path = required_path(&args.deployment_feedback_log, "--deployment-feedback-log")?;
    let signing_key_path = required_path(
        &args.deployment_feedback_signing_key,
        "--deployment-feedback-signing-key",
    )?;
    let key_id = args
        .deployment_feedback_key_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("--deployment-feedback-key-id is required with --deployment-envelope")
        })?;
    let encoded = std::fs::read_to_string(signing_key_path).map_err(|error| {
        anyhow::anyhow!(
            "failed to read feedback signing key {}: {error}",
            signing_key_path.display()
        )
    })?;
    let key_bytes = hex::decode(encoded.trim())
        .map_err(|_| anyhow::anyhow!("feedback signing key must be hex encoded"))?;
    let key_bytes: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("feedback signing key must contain exactly 32 bytes"))?;
    RuntimeFeedbackLog::open(
        feedback_path,
        key_id,
        ed25519_dalek::SigningKey::from_bytes(&key_bytes),
    )
    .map_err(Into::into)
}

fn required_path<'a>(
    path: &'a Option<std::path::PathBuf>,
    flag: &str,
) -> anyhow::Result<&'a std::path::Path> {
    path.as_deref()
        .ok_or_else(|| anyhow::anyhow!("{flag} is required with --deployment-envelope"))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    let bytes = std::fs::read(path)
        .map_err(|error| anyhow::anyhow!("failed to read {}: {error}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| anyhow::anyhow!("invalid JSON in {}: {error}", path.display()))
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

// Legacy config structs removed - now using SystemBuilder from YAML directly

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_startup_allows_empty_operator_control_but_never_a_strategy() {
        let manifest_dir =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
        let path = std::path::Path::new(&manifest_dir).join("../../config/prod/system.yaml");
        let mut config = SystemBuilder::from_yaml(path.to_str().unwrap())
            .unwrap()
            .config()
            .clone();
        assert!(validate_startup_authority(&config, false).is_ok());

        config.quotes_only = false;
        assert!(validate_startup_authority(&config, false).is_ok());
        config.strategies.push(runtime::RuntimeStrategyConfig {
            name: "unsigned".to_string(),
            strategy_type: runtime::StrategyType::Formula,
            symbols: vec![hft_core::Symbol::new("BTCUSDT")],
            params: runtime::StrategyParams::Formula {
                ast: runtime::FactorAst::Terminal(runtime::FactorTerminal::Field(
                    "book_imbalance".into(),
                )),
                max_order_notional: rust_decimal::Decimal::ONE,
                signal_threshold: 0.1,
                target_position: false,
                evaluation_interval_millis: None,
                execution_contract: None,
            },
            risk_limits: runtime::StrategyRiskLimits {
                max_notional: rust_decimal::Decimal::ONE,
                max_position: rust_decimal::Decimal::ONE,
                daily_loss_limit: rust_decimal::Decimal::ONE,
                cooldown_ms: 1,
            },
        });
        assert!(validate_startup_authority(&config, false).is_err());
        assert!(validate_startup_authority(&config, true).is_ok());

        let pm_path = std::path::Path::new(&manifest_dir)
            .join("../../config/dev/polymarket_live.yaml.example");
        let pm_raw = std::fs::read_to_string(pm_path)
            .unwrap()
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), pm_raw).unwrap();
        let pm_config = SystemBuilder::from_yaml(tmp.path().to_str().unwrap())
            .unwrap()
            .config()
            .clone();
        assert_eq!(
            validate_startup_authority(&pm_config, false).is_ok(),
            cfg!(feature = "grpc")
        );
    }

    #[test]
    fn signed_strategy_b_v2_activation_syncs_sentinel_drawdown_without_premature_halt() {
        let mut cfg = SystemConfig::default();
        cfg.risk.max_drawdown_pct = 15.0;
        let enhanced = cfg.risk.enhanced.get_or_insert_with(Default::default);
        enhanced.max_drawdown_pct = 15.0;
        enhanced.cb_drawdown_threshold = 15.0;

        // 1. Default CLI (no explicit --sentinel-drawdown-stop-pct) syncs to signed 15.0%.
        let default_args = Args::parse_from(["hft-live"]);
        let worker_cfg = build_sentinel_worker_config(&default_args, &cfg, true);
        let sentinel_cfg: risk::SentinelConfig = worker_cfg.into();
        assert_eq!(sentinel_cfg.drawdown_stop_pct, 15.0);
        assert_eq!(sentinel_cfg.drawdown_emergency_pct, 15.0);
        assert_eq!(sentinel_cfg.drawdown_warn_pct, 6.0);
        assert_eq!(sentinel_cfg.drawdown_degrade_pct, 12.0);

        let mut sentinel = risk::Sentinel::new(sentinel_cfg);
        for dd in [5.0, 7.0, 11.9] {
            for _ in 0..4 {
                let action = sentinel.check(&risk::SystemStats {
                    drawdown_pct: dd,
                    ..Default::default()
                });
                assert!(
                    !matches!(
                        action,
                        risk::SentinelAction::Stop | risk::SentinelAction::EmergencyExit
                    ),
                    "signed 15% strategy must not Stop/EmergencyExit at {dd}% drawdown"
                );
            }
        }
        assert_eq!(
            sentinel.check(&risk::SystemStats {
                drawdown_pct: 15.0,
                ..Default::default()
            }),
            risk::SentinelAction::EmergencyExit
        );

        // 2. Explicit tighter CLI flag is honored while staying <= signed max_drawdown_pct.
        let tighter_args = Args::parse_from(["hft-live", "--sentinel-drawdown-stop-pct", "4.0"]);
        let tighter_cfg: risk::SentinelConfig =
            build_sentinel_worker_config(&tighter_args, &cfg, true).into();
        assert_eq!(tighter_cfg.drawdown_stop_pct, 4.0);
        assert!((tighter_cfg.drawdown_emergency_pct - 5.6).abs() < 1e-9);

        // 3. Explicit looser CLI flag cannot weaken the signed 15.0% ceiling.
        let looser_args = Args::parse_from(["hft-live", "--sentinel-drawdown-stop-pct", "25.0"]);
        let looser_cfg: risk::SentinelConfig =
            build_sentinel_worker_config(&looser_args, &cfg, true).into();
        assert_eq!(looser_cfg.drawdown_stop_pct, 15.0);
        assert_eq!(looser_cfg.drawdown_emergency_pct, 15.0);

        // 4. Unsigned startup keeps the default 5.0% / 7.0% Sentinel thresholds.
        let unsigned_cfg: risk::SentinelConfig =
            build_sentinel_worker_config(&default_args, &SystemConfig::default(), false).into();
        assert_eq!(unsigned_cfg.drawdown_stop_pct, 5.0);
        assert_eq!(unsigned_cfg.drawdown_emergency_pct, 7.0);
    }

    #[test]
    fn runtime_config_hash_excludes_venue_secrets_but_covers_non_secret_venue_params() {
        let mut base = SystemConfig::default();
        base.venues.push(runtime::VenueConfig {
            name: "bybit".to_string(),
            account_id: Some("acct:bybit-live".to_string()),
            venue_type: runtime::VenueType::Bybit,
            ws_public: Some("wss://stream.bybit.com/v5/public/linear".to_string()),
            ws_private: Some("wss://stream.bybit.com/v5/private".to_string()),
            rest: Some("https://api.bybit.com".to_string()),
            api_key: Some("key-alpha-1".to_string()),
            secret: Some("secret-alpha-1".to_string()),
            passphrase: Some("pass-alpha-1".to_string()),
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Live".to_string()),
            capabilities: runtime::VenueCapabilities::default(),
            inst_type: Some("linear".to_string()),
            simulate_execution: false,
            symbol_catalog: vec![runtime::InstrumentId::new("BTCUSDT@bybit")],
            data_config: None,
            execution_config: Some(serde_yaml::Value::String("fee_bps=5".to_string())),
        });
        let (base_hash, base_risk_hash) = deployment_hashes(&base).expect("base hash");

        // Rotating api_key, secret, passphrase MUST produce the exact same runtime_config_hash!
        let mut rotated = base.clone();
        rotated.venues[0].api_key = Some("key-beta-2-rotated".to_string());
        rotated.venues[0].secret = Some("secret-beta-2-rotated".to_string());
        rotated.venues[0].passphrase = Some("pass-beta-2-rotated".to_string());
        let (rotated_hash, rotated_risk_hash) = deployment_hashes(&rotated).expect("rotated hash");
        assert_eq!(rotated_hash, base_hash);
        assert_eq!(rotated_risk_hash, base_risk_hash);

        let mut cleared = base.clone();
        cleared.venues[0].api_key = None;
        cleared.venues[0].secret = None;
        cleared.venues[0].passphrase = None;
        assert_eq!(deployment_hashes(&cleared).unwrap().0, base_hash);

        // Changing ANY non-secret venue param (symbol, fee, endpoint, capabilities) MUST change hash!
        let mut diff_sym = base.clone();
        diff_sym.venues[0]
            .symbol_catalog
            .push(runtime::InstrumentId::new("ETHUSDT@bybit"));
        assert_ne!(deployment_hashes(&diff_sym).unwrap().0, base_hash);

        let mut diff_fee = base.clone();
        diff_fee.venues[0].execution_config =
            Some(serde_yaml::Value::String("fee_bps=10".to_string()));
        assert_ne!(deployment_hashes(&diff_fee).unwrap().0, base_hash);

        let mut diff_endpoint = base.clone();
        diff_endpoint.venues[0].rest = Some("https://api-testnet.bybit.com".to_string());
        assert_ne!(deployment_hashes(&diff_endpoint).unwrap().0, base_hash);

        let mut diff_caps = base.clone();
        diff_caps.venues[0].capabilities.ws_order_placement =
            !diff_caps.venues[0].capabilities.ws_order_placement;
        assert_ne!(deployment_hashes(&diff_caps).unwrap().0, base_hash);
    }

    #[test]
    fn initial_trading_mode_defaults_normal_for_paper_shadow_and_paused_for_live() {
        use hft_live::deployment_envelope::ActivationMode;

        let paper_cfg = SystemConfig::default();
        assert_eq!(
            resolve_initial_trading_mode(None, Some(ActivationMode::Paper), &paper_cfg),
            InitialTradingMode::Normal
        );
        assert_eq!(
            resolve_initial_trading_mode(None, Some(ActivationMode::Shadow), &paper_cfg),
            InitialTradingMode::Normal
        );
        assert_eq!(
            resolve_initial_trading_mode(None, Some(ActivationMode::LiveSmall), &paper_cfg),
            InitialTradingMode::Paused
        );

        let mut live_cfg = SystemConfig::default();
        live_cfg.venues.push(runtime::VenueConfig {
            name: "bybit".to_string(),
            account_id: None,
            venue_type: runtime::VenueType::Bybit,
            ws_public: None,
            ws_private: None,
            rest: None,
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Live".to_string()),
            capabilities: runtime::VenueCapabilities::default(),
            inst_type: None,
            simulate_execution: false,
            symbol_catalog: vec![],
            data_config: None,
            execution_config: None,
        });
        assert_eq!(
            resolve_initial_trading_mode(None, None, &live_cfg),
            InitialTradingMode::Paused
        );

        // Explicit CLI flags are honored for both paused and normal.
        let paused_args = Args::parse_from(["hft-live", "--initial-trading-mode", "paused"]);
        assert_eq!(
            resolve_initial_trading_mode(
                paused_args.initial_trading_mode.map(Into::into),
                Some(ActivationMode::Paper),
                &paper_cfg
            ),
            InitialTradingMode::Paused
        );
        let normal_args = Args::parse_from(["hft-live", "--initial-trading-mode", "normal"]);
        assert_eq!(
            resolve_initial_trading_mode(
                normal_args.initial_trading_mode.map(Into::into),
                Some(ActivationMode::LiveSmall),
                &live_cfg
            ),
            InitialTradingMode::Normal
        );
    }
}
