use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use hft_collector::polymarket_live_recorder::{
    install_tls_crypto_provider, run_live_recorder, RecorderConfig, RecorderRunOptions,
};

const BUILD_SOURCE_REVISION: &str = match option_env!("MONDAY_SOURCE_REVISION") {
    Some(value) => value,
    None => "unbound-source-revision",
};

#[derive(Debug, Parser)]
#[command(
    name = "polymarket-market-recorder",
    version = BUILD_SOURCE_REVISION,
    about = "Canonical Polymarket live market-tape recorder",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    run: RunArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the live Polymarket market-tape recorder.
    Run(RunArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Recorder TOML config file (required).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Deployment identity for diagnostics.
    #[arg(long)]
    deployment_id: Option<String>,

    /// Write a machine-readable shutdown summary.
    #[arg(long)]
    output_json: Option<PathBuf>,

    /// Required non-executing tape-recorder guard.
    #[arg(long)]
    dry_run: bool,
}

impl Cli {
    fn into_run_options(self) -> Result<RecorderRunOptions, String> {
        let run = match self.command {
            Some(Command::Run(args)) => args,
            None => self.run,
        };
        let config_path = run
            .config
            .ok_or_else(|| "Error: --config is required".to_owned())?;
        Ok(RecorderRunOptions {
            config_path,
            deployment_id: run.deployment_id,
            output_json: run.output_json,
            force_dry_run: run.dry_run,
        })
    }
}

fn init_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "info,hyper_util=off,hyper=off,reqwest=off,h2=off,rustls=off"
            .parse()
            .expect("static tracing filter")
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let options = match cli.into_run_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    };

    install_tls_crypto_provider();
    init_tracing();

    let config = match RecorderConfig::from_file(&options.config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!(
                "Failed to load config {}: {error:#}",
                options.config_path.display()
            );
            std::process::exit(1);
        }
    };

    if let Err(error) = run_live_recorder(&config, &options).await {
        eprintln!("polymarket-market-recorder failed: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, BUILD_SOURCE_REVISION};
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn version_binds_source_revision() {
        let expected = option_env!("MONDAY_SOURCE_REVISION").unwrap_or("unbound-source-revision");
        assert_eq!(BUILD_SOURCE_REVISION, expected);
    }

    #[test]
    fn parses_service_cli_flags_and_optional_run_subcommand() {
        let cli = Cli::try_parse_from([
            "polymarket-market-recorder",
            "--config",
            "/etc/monday/polymarket-market-tape.toml",
            "--deployment-id",
            "polymarket-market-data-ecs",
            "--dry-run",
        ])
        .expect("service args");
        let options = cli.into_run_options().expect("run options");
        assert_eq!(
            options.config_path,
            PathBuf::from("/etc/monday/polymarket-market-tape.toml")
        );
        assert_eq!(
            options.deployment_id.as_deref(),
            Some("polymarket-market-data-ecs")
        );
        assert!(options.force_dry_run);

        let subcommand_cli = Cli::try_parse_from([
            "polymarket-market-recorder",
            "run",
            "--config",
            "/etc/monday/polymarket-market-tape.toml",
            "--dry-run",
        ])
        .expect("run subcommand args");
        let subcommand_options = subcommand_cli.into_run_options().expect("run options");
        assert_eq!(
            subcommand_options.config_path,
            PathBuf::from("/etc/monday/polymarket-market-tape.toml")
        );
        assert!(subcommand_options.force_dry_run);

        let version_err = Cli::try_parse_from(["polymarket-market-recorder", "--version"])
            .expect_err("--version prints version");
        assert_eq!(version_err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            version_err.to_string().trim(),
            format!("polymarket-market-recorder {BUILD_SOURCE_REVISION}")
        );

        let help_err = Cli::try_parse_from(["polymarket-market-recorder", "--help"])
            .expect_err("--help prints help");
        assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
