mod run;

pub fn print_usage() {
    print_usage_for("ploy-runner");
}

fn print_usage_for(program: &str) {
    eprintln!("Usage: {program} [COMMAND] [OPTIONS]");
    eprintln!();
    eprintln!("Commands:");
    eprintln!("  run                       Run the strategy (default)");
    eprintln!();
    eprintln!("Options for 'run':");
    eprintln!("  --config <path>          Unified TOML config file (required)");
    eprintln!("  --deployment-id <id>     Platform deployment identity for order attribution");
    eprintln!("  --output-json <path>     Write a machine-readable runtime evaluation");
    eprintln!("  --dry-run                Force dry-run mode (simulated execution)");
    eprintln!("  --control-generation <generation>  Canonical daemon control generation");
}

fn print_mode_usage(program: &str) {
    eprintln!("Usage: {program} --config <path> [--deployment-id <id>] [--dry-run] [--control-generation <generation>]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --config <path>          Unified TOML config file (required)");
    eprintln!("  --deployment-id <id>     Platform deployment identity for order attribution");
    eprintln!("  --output-json <path>     Write a machine-readable runtime evaluation");
    eprintln!("  --dry-run                Force dry-run mode (simulated execution)");
    eprintln!("  --control-generation <generation>  Canonical daemon control generation");
}

fn program_name(args: &[String]) -> String {
    args.first()
        .and_then(|arg| std::path::Path::new(arg).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("ploy-runner")
        .to_string()
}

pub async fn run_with_args(args: Vec<String>) {
    install_tls_crypto_provider();
    init_tracing();

    let command = args.get(1).map(|s| s.as_str());
    match command {
        Some("run") | None => {
            run::run_command(&args, command).await;
        }
        Some("--help") | Some("-h") => {
            print_usage();
        }
        Some(other) => {
            eprintln!("Unknown command: {other}");
            print_usage();
            std::process::exit(1);
        }
    }
}

pub async fn run_mode_binary(args: Vec<String>) {
    if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) {
        print_mode_usage(&program_name(&args));
        return;
    }

    run_with_args(normalize_mode_args(args)).await;
}

pub async fn run_with_implicit_run_args(args: Vec<String>) {
    run_with_args(normalize_mode_args(args)).await;
}

fn normalize_mode_args(mut args: Vec<String>) -> Vec<String> {
    match args.get(1).map(String::as_str) {
        None
        | Some(
            "--config" | "--deployment-id" | "--output-json" | "--dry-run" | "--control-generation",
        ) => {
            args.insert(1, "run".to_string());
        }
        _ => {}
    }
    args
}

fn install_tls_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_some(),
        "failed to install a process-level Rustls CryptoProvider"
    );
}

fn init_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| {
            "info,hyper_util=off,hyper=off,reqwest=off,h2=off,rustls=off"
                .parse()
                .unwrap()
        })
        .add_directive(
            "polymarket_client_sdk::serde_helpers=error"
                .parse()
                .unwrap(),
        );
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

#[cfg(test)]
mod tls_tests {
    #[test]
    fn runner_installs_a_process_tls_provider() {
        super::install_tls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
