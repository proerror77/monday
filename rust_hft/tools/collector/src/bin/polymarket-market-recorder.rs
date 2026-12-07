use std::path::PathBuf;

use hft_collector::polymarket_live_recorder::{
    install_tls_crypto_provider, run_live_recorder, RecorderConfig, RecorderRunOptions,
};

const BUILD_SOURCE_REVISION: &str = match option_env!("MONDAY_SOURCE_REVISION") {
    Some(value) => value,
    None => "unbound-source-revision",
};

fn print_usage() {
    eprintln!("Usage: polymarket-market-recorder [run] [OPTIONS]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --config <path>          Recorder TOML config file (required)");
    eprintln!("  --deployment-id <id>     Deployment identity for diagnostics");
    eprintln!("  --output-json <path>     Write a machine-readable shutdown summary");
    eprintln!("  --dry-run                Required non-executing tape-recorder guard");
    eprintln!("  --version, -V            Print binary name and bound source revision");
    eprintln!("  --help, -h               Print this help message");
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

enum ParsedCli {
    Version,
    Help,
    Run(RecorderRunOptions),
}

fn parse_args(args: &[String]) -> Result<ParsedCli, String> {
    if matches!(args.get(1).map(String::as_str), Some("--version" | "-V")) {
        return Ok(ParsedCli::Version);
    }
    if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) {
        return Ok(ParsedCli::Help);
    }

    let mut i = if args.get(1).map(String::as_str) == Some("run") {
        2
    } else {
        1
    };
    let mut config_path: Option<PathBuf> = None;
    let mut deployment_id: Option<String> = None;
    let mut output_json: Option<PathBuf> = None;
    let mut force_dry_run = false;

    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                let value = args
                    .get(i + 1)
                    .filter(|next| !next.starts_with("--"))
                    .ok_or_else(|| "Error: --config requires a value".to_owned())?;
                config_path = Some(PathBuf::from(value));
                i += 2;
            }
            "--deployment-id" => {
                let value = args
                    .get(i + 1)
                    .filter(|next| !next.starts_with("--"))
                    .ok_or_else(|| "Error: --deployment-id requires a value".to_owned())?;
                deployment_id = Some(value.clone());
                i += 2;
            }
            "--output-json" => {
                let value = args
                    .get(i + 1)
                    .filter(|next| !next.starts_with("--"))
                    .ok_or_else(|| "Error: --output-json requires a value".to_owned())?;
                output_json = Some(PathBuf::from(value));
                i += 2;
            }
            "--dry-run" => {
                force_dry_run = true;
                i += 1;
            }
            "--help" | "-h" => return Ok(ParsedCli::Help),
            "--version" | "-V" => return Ok(ParsedCli::Version),
            other => return Err(format!("Unknown argument: {other}")),
        }
    }

    let config_path = config_path.ok_or_else(|| "Error: --config is required".to_owned())?;
    Ok(ParsedCli::Run(RecorderRunOptions {
        config_path,
        deployment_id,
        output_json,
        force_dry_run,
    }))
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.into_string().expect("arguments must be valid UTF-8"))
        .collect();

    let options = match parse_args(&args) {
        Ok(ParsedCli::Version) => {
            println!("polymarket-market-recorder {BUILD_SOURCE_REVISION}");
            return;
        }
        Ok(ParsedCli::Help) => {
            print_usage();
            return;
        }
        Ok(ParsedCli::Run(options)) => options,
        Err(message) => {
            eprintln!("{message}");
            print_usage();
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
    use super::{parse_args, ParsedCli, BUILD_SOURCE_REVISION};
    use std::path::PathBuf;

    #[test]
    fn version_binds_source_revision() {
        let expected = option_env!("MONDAY_SOURCE_REVISION").unwrap_or("unbound-source-revision");
        assert_eq!(BUILD_SOURCE_REVISION, expected);
    }

    #[test]
    fn parses_service_cli_flags_and_optional_run_subcommand() {
        let args = vec![
            "polymarket-market-recorder".to_owned(),
            "--config".to_owned(),
            "/etc/monday/polymarket-market-tape.toml".to_owned(),
            "--deployment-id".to_owned(),
            "polymarket-market-data-ecs".to_owned(),
            "--dry-run".to_owned(),
        ];
        let ParsedCli::Run(options) = parse_args(&args).expect("service args") else {
            panic!("expected Run");
        };
        assert_eq!(
            options.config_path,
            PathBuf::from("/etc/monday/polymarket-market-tape.toml")
        );
        assert_eq!(
            options.deployment_id.as_deref(),
            Some("polymarket-market-data-ecs")
        );
        assert!(options.force_dry_run);

        let version_args = vec![
            "polymarket-market-recorder".to_owned(),
            "--version".to_owned(),
        ];
        assert!(matches!(parse_args(&version_args), Ok(ParsedCli::Version)));

        let help_args = vec![
            "polymarket-market-recorder".to_owned(),
            "--dry-run".to_owned(),
            "--help".to_owned(),
        ];
        assert!(matches!(parse_args(&help_args), Ok(ParsedCli::Help)));
    }
}
