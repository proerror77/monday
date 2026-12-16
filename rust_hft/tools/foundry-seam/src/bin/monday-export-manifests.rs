//! CLI entrypoint for `monday-export-manifests`.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::Parser;
use hft_foundry_seam::exporter::{export_manifests, ExportConfig};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "monday-export-manifests",
    about = "Stateless read-only exporter producing an atomic monday-foundry-seam/v1 bundle"
)]
struct Cli {
    /// Output directory for `<domain>.json` manifests and `manifest-index.json`.
    #[arg(long)]
    out: PathBuf,
    /// Optional read-only path to live `system.yaml`.
    #[arg(long)]
    system_config: Option<PathBuf>,
    /// Optional read-only path to signed `feedback.jsonl`.
    #[arg(long)]
    feedback_log: Option<PathBuf>,
    /// Optional read-only path to trusted Ed25519 verifying keys JSON map.
    #[arg(long)]
    trusted_keys: Option<PathBuf>,
    /// Optional read-only directory of collector `.sha256` / completeness manifests.
    #[arg(long)]
    collector_receipts_dir: Option<PathBuf>,
    /// Optional read-only directory of host health probe snapshots.
    #[arg(long)]
    host_health_dir: Option<PathBuf>,
    /// Optional read-only directory of research metadata summaries (no raw holdout rows).
    #[arg(long)]
    research_dir: Option<PathBuf>,
    /// Optional read-only directory of validated `monday.execution_quality_rollup.v1` JSON files.
    #[arg(long)]
    execution_rollups_dir: Option<PathBuf>,
    /// Optional read-only directory of validated `monday.account_ledger_projection.v1` JSON files.
    #[arg(long)]
    ledger_projections_dir: Option<PathBuf>,
    /// Optional Monday repository commit SHA recorded in `manifest-index.json`.
    #[arg(long)]
    monday_commit: Option<String>,
    /// Optional scope label prefix (default: monday-workstation).
    #[arg(long, default_value = "monday-workstation")]
    scope: String,
    /// Optional explicit RFC-3339 UTC timestamp (defaults to current UTC clock).
    #[arg(long)]
    generated_at: Option<DateTime<Utc>>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI entrypoint wall-clock fallback when --generated-at is omitted"
)]
fn resolve_timestamp(explicit: Option<DateTime<Utc>>) -> DateTime<Utc> {
    explicit.unwrap_or_else(Utc::now)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg = ExportConfig {
        out_dir: cli.out,
        system_config: cli.system_config,
        feedback_log: cli.feedback_log,
        trusted_keys: cli.trusted_keys,
        collector_receipts_dir: cli.collector_receipts_dir,
        host_health_dir: cli.host_health_dir,
        research_dir: cli.research_dir,
        execution_rollups_dir: cli.execution_rollups_dir,
        ledger_projections_dir: cli.ledger_projections_dir,
        monday_commit: cli.monday_commit,
        scope: cli.scope,
        generated_at: resolve_timestamp(cli.generated_at),
    };
    match export_manifests(&cfg) {
        Ok(summary) => match serde_json::to_string_pretty(&summary) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("failed to render export summary: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("monday-export-manifests failed: {error}");
            ExitCode::FAILURE
        }
    }
}
