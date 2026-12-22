#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use hft_deep_wick_live::bybit_v5::{
    BybitV5PrivateClient, BybitV5PublicClient, DEFAULT_BYBIT_REST_URL,
};
use hft_deep_wick_live::envelope::{
    load_envelope, save_envelope, sign_envelope, verify_envelope, SignEnvelopeRequest,
    VerifyEnvelopeParams,
};
use hft_deep_wick_live::runner::{
    run_flatten, run_preflight, DeepWickRunner, FlattenRequest, PreflightRequest, RunnerConfig,
};
use hft_deep_wick_live::spec::{
    spec_for_profile, spec_sha256, ExecutionMode, StrategyProfile, SPEC_VERSION,
};
use hft_deep_wick_live::storage::acquire_state_lock;
use hft_deep_wick_live::{Clock, DeepWickError, DwResult, SystemClock};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(name = "monday-deep-wick-live")]
#[command(about = "Monday native Rust Deep Wick LiveSmall runtime CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    VerifySpec {
        #[arg(long, value_enum, default_value_t = StrategyProfile::DeepWick180Micro)]
        profile: StrategyProfile,
    },
    SignEnvelope {
        #[arg(long)]
        account_id: String,
        #[arg(long, value_enum, default_value_t = StrategyProfile::DeepWick180Micro)]
        profile: StrategyProfile,
        #[arg(long)]
        max_nav_usd: f64,
        #[arg(long)]
        max_order_usd: f64,
        #[arg(long)]
        max_concurrent: usize,
        #[arg(long)]
        daily_new_entry_halt_usd: f64,
        #[arg(long, default_value_t = 35.0)]
        max_slippage_bps: f64,
        #[arg(long, default_value_t = 30)]
        valid_days: i64,
        #[arg(long)]
        output: PathBuf,
    },
    VerifyEnvelope {
        #[arg(long)]
        envelope: PathBuf,
        #[arg(long, value_enum)]
        expected_profile: StrategyProfile,
    },
    Preflight {
        #[arg(long, value_enum)]
        profile: StrategyProfile,
        #[arg(long)]
        envelope: PathBuf,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        model_path: Option<PathBuf>,
        #[arg(long)]
        allow_existing_positions: bool,
    },
    Run {
        #[arg(long, value_enum, default_value_t = ExecutionMode::Shadow)]
        mode: ExecutionMode,
        #[arg(long, value_enum, default_value_t = StrategyProfile::DeepWick180Micro)]
        profile: StrategyProfile,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        envelope: Option<PathBuf>,
        #[arg(long)]
        model_path: Option<PathBuf>,
        #[arg(long)]
        confirm_live_small: bool,
        #[arg(long)]
        max_runtime_seconds: Option<f64>,
    },
    Flatten {
        #[arg(long, value_enum)]
        profile: StrategyProfile,
        #[arg(long)]
        envelope: PathBuf,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        confirm_live_small: bool,
        #[arg(long, default_value = "operator_requested_flatten")]
        reason: String,
    },
}

fn read_hmac_secret_from_env() -> DwResult<String> {
    let secret = std::env::var("MONDAY_ENVELOPE_HMAC_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if secret.is_empty() {
        return Err(DeepWickError::Envelope(
            "MONDAY_ENVELOPE_HMAC_KEY must be set in environment".to_string(),
        ));
    }
    Ok(secret)
}

async fn execute(cli: Cli) -> DwResult<serde_json::Value> {
    let clock = Arc::new(SystemClock);
    match cli.command {
        Commands::VerifySpec { profile } => {
            let spec = spec_for_profile(profile);
            Ok(json!({
                "event": "spec_verified",
                "profile": profile.as_str(),
                "spec": spec,
                "spec_sha256": spec_sha256(profile)?,
                "spec_version": SPEC_VERSION,
            }))
        }
        Commands::SignEnvelope {
            account_id,
            profile,
            max_nav_usd,
            max_order_usd,
            max_concurrent,
            daily_new_entry_halt_usd,
            max_slippage_bps,
            valid_days,
            output,
        } => {
            let hmac_secret = read_hmac_secret_from_env()?;
            let env = sign_envelope(&SignEnvelopeRequest {
                account_id,
                profile,
                max_nav_usd,
                max_order_usd,
                max_concurrent,
                daily_new_entry_halt_usd,
                max_slippage_bps,
                valid_days,
                hmac_secret,
                now_utc: clock.now_utc(),
                envelope_id: None,
            })?;
            save_envelope(&output, &env)?;
            Ok(json!({
                "account_id": env.account_id,
                "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
                "envelope_id": env.envelope_id,
                "event": "envelope_signed",
                "expires_at_utc": env.expires_at_utc,
                "max_concurrent": env.max_concurrent,
                "max_nav_usd": env.max_nav_usd,
                "max_order_usd": env.max_order_usd,
                "output": output.display().to_string(),
                "profile": env.profile,
                "spec_sha256": env.spec_sha256,
            }))
        }
        Commands::VerifyEnvelope {
            envelope,
            expected_profile,
        } => {
            let hmac_secret = read_hmac_secret_from_env()?;
            let env = load_envelope(&envelope)?;
            verify_envelope(
                &env,
                &VerifyEnvelopeParams {
                    expected_profile,
                    hmac_secret: &hmac_secret,
                    now_utc: clock.now_utc(),
                    authenticated_account_id: None,
                    nav_usd: None,
                    allow_nav_above_cap_for_reduce_only: false,
                    spec: None,
                },
            )?;
            Ok(json!({
                "account_id": env.account_id,
                "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
                "envelope_id": env.envelope_id,
                "event": "envelope_verified",
                "expires_at_utc": env.expires_at_utc,
                "max_concurrent": env.max_concurrent,
                "max_nav_usd": env.max_nav_usd,
                "max_order_usd": env.max_order_usd,
                "max_slippage_bps": env.max_slippage_bps,
                "profile": env.profile,
                "spec_sha256": env.spec_sha256,
                "spec_version": env.spec_version,
            }))
        }
        Commands::Preflight {
            profile,
            envelope,
            state_dir,
            model_path,
            allow_existing_positions,
        } => {
            let spec = spec_for_profile(profile);
            let env = load_envelope(&envelope)?;
            let priv_cli = BybitV5PrivateClient::from_env(env, profile, spec, false)?;
            let pub_cli =
                BybitV5PublicClient::new(DEFAULT_BYBIT_REST_URL, Duration::from_secs(15))?;
            run_preflight(&PreflightRequest {
                profile,
                envelope_path: &envelope,
                state_dir: &state_dir,
                model_path: model_path.as_deref(),
                allow_existing_positions,
                public_client: &pub_cli,
                private_client: &priv_cli,
                clock: clock.as_ref(),
            })
            .await
        }
        Commands::Flatten {
            profile,
            envelope,
            state_dir,
            confirm_live_small,
            reason,
        } => {
            let spec = spec_for_profile(profile);
            let env = load_envelope(&envelope)?;
            let priv_cli = BybitV5PrivateClient::from_env(env, profile, spec, confirm_live_small)?;
            let pub_cli =
                BybitV5PublicClient::new(DEFAULT_BYBIT_REST_URL, Duration::from_secs(15))?;
            run_flatten(&FlattenRequest {
                profile,
                envelope_path: &envelope,
                state_dir: &state_dir,
                confirm_live_small,
                reason: &reason,
                public_client: &pub_cli,
                private_client: &priv_cli,
                clock: clock.as_ref(),
                retry_delay: Duration::from_secs(1),
            })
            .await
        }
        Commands::Run {
            mode,
            profile,
            state_dir,
            envelope,
            model_path,
            confirm_live_small,
            max_runtime_seconds,
        } => {
            let _lock = acquire_state_lock(&state_dir)?;
            let (priv_cli, env_opt) = if mode == ExecutionMode::LiveSmall {
                if !confirm_live_small {
                    return Err(DeepWickError::Envelope(
                        "run --mode live_small requires --confirm-live-small".to_string(),
                    ));
                }
                let env_path = envelope.ok_or_else(|| {
                    DeepWickError::Envelope("run --mode live_small requires --envelope".to_string())
                })?;
                let env = load_envelope(&env_path)?;
                let spec = spec_for_profile(profile);
                let cli = BybitV5PrivateClient::from_env(env.clone(), profile, spec, true)?;
                (
                    Some(
                        Arc::new(cli) as Arc<dyn hft_deep_wick_live::bybit_v5::PrivateExecutionApi>
                    ),
                    Some(env),
                )
            } else {
                (None, None)
            };
            let pub_cli = Arc::new(BybitV5PublicClient::new(
                DEFAULT_BYBIT_REST_URL,
                Duration::from_secs(15),
            )?);
            let runner = Arc::new(DeepWickRunner::new(RunnerConfig {
                profile,
                mode,
                state_dir,
                model_path,
                public_client: pub_cli,
                private_client: priv_cli,
                envelope: env_opt,
                ws_url: RunnerConfig::default_ws_url(),
                ws_allowed_hosts: RunnerConfig::default_ws_allowed_hosts(),
                reconcile_interval: Duration::from_secs(2),
                clock,
            })?);
            runner.run(max_runtime_seconds).await
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match execute(cli).await {
        Ok(val) => {
            match serde_json::to_string_pretty(&val) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!(
                        "{{\"event\":\"rejected_fail_closed\",\"error\":\"serialize output failed: {err}\"}}"
                    );
                    return ExitCode::from(2);
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let out = json!({
                "error": err.to_string(),
                "event": "rejected_fail_closed",
            });
            eprintln!(
                "{}",
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
            );
            ExitCode::from(2)
        }
    }
}
