//! CLI entrypoint for pull-based out-of-band governance executor `monday-executor`.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand};
use hft_foundry_seam::executor::{
    execute_intent, load_intent_file, replay_receipt_file, resolve_bearer_token, CommandAllowlist,
    ExecuteOptions, FoundryHttpClient, FoundryTargetConfig,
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
    /// Foundry Ontology namespace (or FOUNDRY_ONTOLOGY; default: MondayV2).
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
    let token_inline = target
        .token
        .clone()
        .or_else(|| env_nonempty("FOUNDRY_TOKEN"));
    let token_file = target
        .token_file
        .clone()
        .or_else(|| env_nonempty("FOUNDRY_TOKEN_FILE").map(PathBuf::from));
    let token = resolve_bearer_token(token_inline, token_file.as_deref())?;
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
