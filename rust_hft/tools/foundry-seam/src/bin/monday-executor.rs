//! CLI entrypoint for pull-based out-of-band governance executor `monday-executor`.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand};
use hft_foundry_seam::executor::{
    execute_intent, execute_v3_mandate, fetch_v3_mandate_intent, heartbeat_v3_mandate,
    load_intent_file, mandate_needs_heartbeat, poll_v3_actionable_mandates,
    poll_v3_active_governed_mandates, replay_receipt_file, replay_v3_receipt, resolve_bearer_token,
    CommandAllowlist, ExecuteOptions, FoundryHttpClient, FoundryTargetConfig, V3ExecuteOptions,
};
use hft_foundry_seam::SeamError;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "monday-executor",
    about = "Pull-based out-of-band governance intent executor and durable receipt loop"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Args, Clone)]
struct TargetArgs {
    /// Unified MDN Foundry HTTP base URL (or FOUNDRY_URL; must not embed credentials).
    #[arg(long)]
    foundry_url: Option<String>,
    /// Foundry Organization RLS namespace (or FOUNDRY_ORG; default: monday).
    #[arg(long)]
    org: Option<String>,
    /// Foundry Ontology namespace (or FOUNDRY_ONTOLOGY; default: MondayV3).
    #[arg(long)]
    ontology: Option<String>,
    /// Bearer token for Foundry HTTP requests (or FOUNDRY_TOKEN).
    #[arg(long)]
    token: Option<String>,
    /// File containing Bearer token for Foundry HTTP requests (or FOUNDRY_TOKEN_FILE).
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Explicitly allow posting fixture-originated receipts to a loopback test server only.
    #[arg(long, default_value_t = false)]
    allow_test_target: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Poll Foundry for actionable StrategyDeployment intents and execute them.
    Poll {
        #[command(flatten)]
        target: TargetArgs,
        /// Directory where verified receipts are atomically persisted BEFORE posting.
        #[arg(long)]
        receipt_dir: PathBuf,
        /// JSON allowlist of host command templates (no shell interpolation).
        #[arg(long)]
        allowlist: PathBuf,
        /// Stable executor identity recorded in `verifiedSource`.
        #[arg(long, default_value = "monday-executor")]
        executor_id: String,
        /// Run a single poll cycle and exit.
        #[arg(long, default_value_t = false)]
        once: bool,
        /// Poll interval in seconds when not using `--once`.
        #[arg(long, default_value_t = 30)]
        interval_secs: u64,
        /// Optional maximum poll iterations before exiting.
        #[arg(long)]
        max_iterations: Option<u64>,
        /// Validate intents without running host commands or posting receipts.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Optional explicit RFC-3339 UTC timestamp.
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Execute one explicit intent from `--deployment-id` (Foundry) or `--intent-file` (fixture).
    ExecuteIntent {
        #[command(flatten)]
        target: TargetArgs,
        /// Live StrategyDeployment ID to fetch from `--foundry-url`.
        #[arg(long)]
        deployment_id: Option<String>,
        /// Offline/fixture DeploymentIntentBundle JSON file.
        #[arg(long)]
        intent_file: Option<PathBuf>,
        /// Directory where verified receipts are atomically persisted BEFORE posting.
        #[arg(long)]
        receipt_dir: PathBuf,
        /// JSON allowlist of host command templates (no shell interpolation).
        #[arg(long)]
        allowlist: PathBuf,
        /// Stable executor identity recorded in `verifiedSource`.
        #[arg(long, default_value = "monday-executor")]
        executor_id: String,
        /// Validate intent without running host commands or posting receipts.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Optional explicit RFC-3339 UTC timestamp.
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Replay a verified local v2 receipt to Foundry without re-running commands.
    ///
    /// Before cutover, inventory v1 receipts on every executor host and in Foundry.
    /// Reconcile unfinished operations against the host and ledger. Never rerun them.
    /// Archive reconciled originals read-only outside active receipt directories
    /// to avoid collisions with truncated v1 names. Never relabel files or backfill evidence.
    ReplayReceipt {
        #[command(flatten)]
        target: TargetArgs,
        /// Path to the persisted receipt JSON file.
        #[arg(long)]
        receipt_file: PathBuf,
        /// Optional explicit RFC-3339 UTC timestamp.
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Submit a verified V3 receipt without running any host commands.
    ReplayV3Receipt {
        #[command(flatten)]
        target: TargetArgs,
        /// Original receipt under the executor's receipt directory.
        #[arg(long)]
        receipt_file: PathBuf,
        /// Permit confirmation of a live activation only after fresh readiness checks.
        #[arg(long)]
        allow_live: bool,
    },
    /// Poll MondayV3 for actionable TradingMandate intents (Activating / SuspensionRequested / RetirementRequested).
    PollV3 {
        #[command(flatten)]
        target: TargetArgs,
        /// Directory where verified V3 receipts are atomically persisted BEFORE posting.
        #[arg(long)]
        receipt_dir: PathBuf,
        /// Directory where compiled Ontology bundles are atomically materialized for host runners.
        #[arg(long)]
        bundle_dir: PathBuf,
        /// JSON allowlist of host command templates (no shell interpolation).
        #[arg(long)]
        allowlist: PathBuf,
        /// Stable executor identity recorded in `verifiedSource`.
        #[arg(long, default_value = "gcp-v3-executor")]
        executor_id: String,
        /// Provider/node reference recorded in `ExecutionReceipt.providerRef`.
        #[arg(long, default_value = "gcp-monday-control-plane")]
        provider_ref: String,
        /// Run a single poll cycle and exit.
        #[arg(long, default_value_t = false)]
        once: bool,
        /// Poll interval in seconds when not using `--once`.
        #[arg(long, default_value_t = 15)]
        interval_secs: u64,
        /// Interval in seconds between read-only host readback heartbeats for active gov:* mandates (0 disables).
        #[arg(long, default_value_t = 60)]
        heartbeat_interval_secs: u64,
        /// Optional maximum poll iterations before exiting.
        #[arg(long)]
        max_iterations: Option<u64>,
        /// Explicitly allow live execution (default false: fail-closed on live mandates).
        #[arg(long, default_value_t = false)]
        allow_live: bool,
        /// Validate intents without mutating host state or posting receipts.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Optional explicit RFC-3339 UTC timestamp.
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Execute one explicit MondayV3 TradingMandate by ID.
    ExecuteV3Mandate {
        #[command(flatten)]
        target: TargetArgs,
        /// Live TradingMandate ID to fetch from `--foundry-url`.
        #[arg(long)]
        mandate_id: String,
        /// Directory where verified V3 receipts are atomically persisted BEFORE posting.
        #[arg(long)]
        receipt_dir: PathBuf,
        /// Directory where compiled Ontology bundles are atomically materialized for host runners.
        #[arg(long)]
        bundle_dir: PathBuf,
        /// JSON allowlist of host command templates (no shell interpolation).
        #[arg(long)]
        allowlist: PathBuf,
        /// Stable executor identity recorded in `verifiedSource`.
        #[arg(long, default_value = "gcp-v3-executor")]
        executor_id: String,
        /// Provider/node reference recorded in `ExecutionReceipt.providerRef`.
        #[arg(long, default_value = "gcp-monday-control-plane")]
        provider_ref: String,
        /// Explicitly allow live execution (default false: fail-closed on live mandates).
        #[arg(long, default_value_t = false)]
        allow_live: bool,
        /// Validate intent without mutating host state or posting receipts.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Optional explicit RFC-3339 UTC timestamp.
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI entrypoint wall-clock fallback when --now is omitted"
)]
fn resolve_now(explicit: Option<DateTime<Utc>>) -> DateTime<Utc> {
    explicit.unwrap_or_else(Utc::now)
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_target(target: &TargetArgs) -> Result<Option<FoundryTargetConfig>, SeamError> {
    let Some(raw_url) = target
        .foundry_url
        .clone()
        .or_else(|| env_nonempty("FOUNDRY_URL"))
    else {
        return Ok(None);
    };
    // Resolve explicit flags as a pair. An ambient inline token must not mask a rotating file.
    let token = if target.token.is_some() || target.token_file.is_some() {
        resolve_bearer_token(target.token.clone(), target.token_file.as_deref())?
    } else {
        let path = env_nonempty("FOUNDRY_TOKEN_FILE").map(PathBuf::from);
        resolve_bearer_token(env_nonempty("FOUNDRY_TOKEN"), path.as_deref())?
    };
    let cfg = FoundryTargetConfig::new(
        &raw_url,
        target.org.clone().or_else(|| env_nonempty("FOUNDRY_ORG")),
        target
            .ontology
            .clone()
            .or_else(|| env_nonempty("FOUNDRY_ONTOLOGY")),
        token,
        target.allow_test_target,
    )?;
    Ok(Some(cfg))
}

async fn run(cli: Cli) -> Result<serde_json::Value, SeamError> {
    match cli.command {
        Commands::Poll {
            target,
            receipt_dir,
            allowlist,
            executor_id,
            once,
            interval_secs,
            max_iterations,
            dry_run,
            now,
        } => {
            let foundry = build_target(&target)?.ok_or_else(|| {
                SeamError::Validation("poll requires --foundry-url (or FOUNDRY_URL)".to_string())
            })?;
            let allowlist = CommandAllowlist::load(&allowlist)?;
            let client = FoundryHttpClient::new(foundry.clone())?;
            let mut iteration = 0_u64;
            let mut reports = Vec::new();
            loop {
                iteration += 1;
                let intents = client.poll_actionable_intents().await?;
                let current_now = resolve_now(now);
                let opts = ExecuteOptions {
                    receipt_dir: receipt_dir.clone(),
                    executor_id: executor_id.clone(),
                    allowlist: allowlist.clone(),
                    foundry: Some(foundry.clone()),
                    is_fixture: false,
                    dry_run,
                    now: current_now,
                };
                for intent in &intents {
                    reports.push(execute_intent(intent, &opts).await?);
                }
                if once || max_iterations.is_some_and(|max| iteration >= max) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(interval_secs.max(1))).await;
            }
            Ok(serde_json::to_value(reports)?)
        }
        Commands::ExecuteIntent {
            target,
            deployment_id,
            intent_file,
            receipt_dir,
            allowlist,
            executor_id,
            dry_run,
            now,
        } => {
            let allowlist = CommandAllowlist::load(&allowlist)?;
            let foundry = build_target(&target)?;
            let (bundle, is_fixture) = match (deployment_id, intent_file) {
                (Some(_), Some(_)) => {
                    return Err(SeamError::Validation(
                        "pass either --deployment-id or --intent-file, not both".to_string(),
                    ));
                }
                (None, None) => {
                    return Err(SeamError::Validation(
                        "execute-intent requires either --deployment-id or --intent-file"
                            .to_string(),
                    ));
                }
                (Some(dep_id), None) => {
                    let target_cfg = foundry.clone().ok_or_else(|| {
                        SeamError::Validation(
                            "--deployment-id requires --foundry-url (or FOUNDRY_URL)".to_string(),
                        )
                    })?;
                    let client = FoundryHttpClient::new(target_cfg)?;
                    (client.fetch_deployment_intent(&dep_id).await?, false)
                }
                (None, Some(path)) => (load_intent_file(&path)?, true),
            };
            let opts = ExecuteOptions {
                receipt_dir,
                executor_id,
                allowlist,
                foundry,
                is_fixture,
                dry_run,
                now: resolve_now(now),
            };
            let report = execute_intent(&bundle, &opts).await?;
            Ok(serde_json::to_value(report)?)
        }
        Commands::ReplayReceipt {
            target,
            receipt_file,
            now,
        } => {
            let foundry = build_target(&target)?.ok_or_else(|| {
                SeamError::Validation(
                    "replay-receipt requires --foundry-url (or FOUNDRY_URL)".to_string(),
                )
            })?;
            let report = replay_receipt_file(&receipt_file, &foundry, resolve_now(now)).await?;
            Ok(serde_json::to_value(report)?)
        }
        Commands::ReplayV3Receipt {
            target,
            receipt_file,
            allow_live,
        } => {
            let foundry = build_target(&target)?.ok_or_else(|| {
                SeamError::Validation(
                    "replay-v3-receipt requires --foundry-url (or FOUNDRY_URL)".into(),
                )
            })?;
            Ok(serde_json::to_value(
                replay_v3_receipt(&receipt_file, &foundry, allow_live).await?,
            )?)
        }
        Commands::PollV3 {
            target,
            receipt_dir,
            bundle_dir,
            allowlist,
            executor_id,
            provider_ref,
            once,
            interval_secs,
            heartbeat_interval_secs,
            max_iterations,
            allow_live,
            dry_run,
            now,
        } => {
            let allowlist = CommandAllowlist::load(&allowlist)?;
            let mut iteration = 0_u64;
            let mut reports = Vec::new();
            loop {
                iteration += 1;
                // Re-read bearer token from --token-file every cycle so rotating JWTs never expire a daemon.
                let foundry = build_target(&target)?.ok_or_else(|| {
                    SeamError::Validation(
                        "poll-v3 requires --foundry-url (or FOUNDRY_URL)".to_string(),
                    )
                })?;
                let client = FoundryHttpClient::new(foundry.clone())?;
                match poll_v3_actionable_mandates(&client).await {
                    Ok(intents) => {
                        let current_now = resolve_now(now);
                        let opts = V3ExecuteOptions {
                            receipt_dir: receipt_dir.clone(),
                            bundle_dir: bundle_dir.clone(),
                            executor_id: executor_id.clone(),
                            provider_ref: provider_ref.clone(),
                            allowlist: allowlist.clone(),
                            foundry: foundry.clone(),
                            allow_live,
                            dry_run,
                            now: current_now,
                        };
                        for intent in &intents {
                            match execute_v3_mandate(intent, &opts).await {
                                Ok(report) => {
                                    if !once {
                                        if let Ok(line) = serde_json::to_string(&report) {
                                            eprintln!("[monday-executor:v3] executed: {line}");
                                        }
                                    }
                                    reports.push(report);
                                }
                                Err(err) if !once => {
                                    eprintln!(
                                        "[monday-executor:v3] mandate '{}' rejected/failed: {err}",
                                        intent.mandate.mandate_id
                                    );
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    }
                    Err(err) if !once => {
                        eprintln!("[monday-executor:v3] poll error: {err}");
                    }
                    Err(err) => return Err(err),
                }
                if heartbeat_interval_secs > 0 {
                    let hb_now = resolve_now(now);
                    let hb_opts = V3ExecuteOptions {
                        receipt_dir: receipt_dir.clone(),
                        bundle_dir: bundle_dir.clone(),
                        executor_id: executor_id.clone(),
                        provider_ref: provider_ref.clone(),
                        allowlist: allowlist.clone(),
                        foundry: foundry.clone(),
                        allow_live,
                        dry_run,
                        now: hb_now,
                    };
                    match poll_v3_active_governed_mandates(&client).await {
                        Ok(active_mandates) => {
                            for mandate in &active_mandates {
                                if !mandate_needs_heartbeat(
                                    mandate,
                                    hb_now,
                                    heartbeat_interval_secs,
                                ) {
                                    continue;
                                }
                                match heartbeat_v3_mandate(&client, mandate, &hb_opts).await {
                                    Ok(hb_report) => {
                                        if !once {
                                            if let Ok(line) = serde_json::to_string(&hb_report) {
                                                eprintln!("[monday-executor:v3] heartbeat: {line}");
                                            }
                                        }
                                    }
                                    Err(err) if !once => {
                                        eprintln!(
                                            "[monday-executor:v3] heartbeat '{}' failed: {err}",
                                            mandate.mandate_id
                                        );
                                    }
                                    Err(err) => return Err(err),
                                }
                            }
                        }
                        Err(err) if !once => {
                            eprintln!("[monday-executor:v3] active heartbeat poll error: {err}");
                        }
                        Err(err) => return Err(err),
                    }
                }
                if once || max_iterations.is_some_and(|max| iteration >= max) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(interval_secs.max(1))).await;
            }
            Ok(serde_json::to_value(reports)?)
        }
        Commands::ExecuteV3Mandate {
            target,
            mandate_id,
            receipt_dir,
            bundle_dir,
            allowlist,
            executor_id,
            provider_ref,
            allow_live,
            dry_run,
            now,
        } => {
            let foundry = build_target(&target)?.ok_or_else(|| {
                SeamError::Validation(
                    "execute-v3-mandate requires --foundry-url (or FOUNDRY_URL)".to_string(),
                )
            })?;
            let allowlist = CommandAllowlist::load(&allowlist)?;
            let client = FoundryHttpClient::new(foundry.clone())?;
            let intent = fetch_v3_mandate_intent(&client, &mandate_id).await?;
            let opts = V3ExecuteOptions {
                receipt_dir,
                bundle_dir,
                executor_id,
                provider_ref,
                allowlist,
                foundry,
                allow_live,
                dry_run,
                now: resolve_now(now),
            };
            let report = execute_v3_mandate(&intent, &opts).await?;
            Ok(serde_json::to_value(report)?)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("failed to format output JSON: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("monday-executor failed: {error}");
            ExitCode::FAILURE
        }
    }
}
