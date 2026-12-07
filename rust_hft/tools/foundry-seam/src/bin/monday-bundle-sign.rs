//! CLI entrypoint for standalone stateless Ed25519 signer `monday-bundle-sign`.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use hft_foundry_seam::bundle_sign::{
    generate_keypair, seal_runtime_bundle, sign_deployment_envelope_file,
    verify_deployment_envelope_file, VerifyEnvelopeRequest,
};
use hft_foundry_seam::SeamError;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "monday-bundle-sign",
    about = "Stateless offline Ed25519 signer and verifier for monday.runtime_bundle.v1 and SignedDeploymentEnvelope"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Generate a fresh Ed25519 keypair (0600 hex private key + optional trusted-keys JSON map).
    Keygen {
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        private_key_out: PathBuf,
        #[arg(long)]
        public_key_out: Option<PathBuf>,
    },
    /// Validate and finalize a `monday.runtime_bundle.v1` JSON artifact (plus optional detached Ed25519 attestation).
    SignBundle {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        signing_key: Option<PathBuf>,
        #[arg(long)]
        key_id: Option<String>,
        #[arg(long)]
        attestation_out: Option<PathBuf>,
    },
    /// Sign a DeploymentEnvelope into a SignedDeploymentEnvelope matching hft-live verification.
    SignEnvelope {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        signing_key: PathBuf,
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        output: PathBuf,
        /// Optional finalized RuntimeBundle JSON to cross-check binding before signing.
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Verify a SignedDeploymentEnvelope against trusted keys, optional RuntimeEnvelopePolicy, and optional RuntimeBundle.
    VerifyEnvelope {
        #[arg(long)]
        envelope: PathBuf,
        #[arg(long)]
        trusted_keys: PathBuf,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long)]
        runtime_config_hash: Option<String>,
        #[arg(long)]
        risk_policy_hash: Option<String>,
        #[arg(long)]
        bundle: Option<PathBuf>,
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

fn run(cli: Cli) -> Result<serde_json::Value, SeamError> {
    match cli.command {
        Commands::Keygen {
            key_id,
            private_key_out,
            public_key_out,
        } => {
            let out = generate_keypair(&key_id, &private_key_out, public_key_out.as_deref())?;
            Ok(serde_json::to_value(out)?)
        }
        Commands::SignBundle {
            input,
            output,
            signing_key,
            key_id,
            attestation_out,
        } => {
            let out = seal_runtime_bundle(
                &input,
                &output,
                signing_key.as_deref(),
                key_id.as_deref(),
                attestation_out.as_deref(),
            )?;
            Ok(serde_json::to_value(out)?)
        }
        Commands::SignEnvelope {
            input,
            signing_key,
            key_id,
            output,
            bundle,
        } => {
            let out = sign_deployment_envelope_file(
                &input,
                &signing_key,
                &key_id,
                &output,
                bundle.as_deref(),
            )?;
            Ok(serde_json::to_value(out)?)
        }
        Commands::VerifyEnvelope {
            envelope,
            trusted_keys,
            policy,
            runtime_config_hash,
            risk_policy_hash,
            bundle,
            now,
        } => {
            let req = VerifyEnvelopeRequest {
                envelope_path: envelope,
                trusted_keys_path: trusted_keys,
                policy_path: policy,
                runtime_config_hash,
                risk_policy_hash,
                bundle_path: bundle,
                now: resolve_now(now),
            };
            let out = verify_deployment_envelope_file(&req)?;
            Ok(serde_json::to_value(out)?)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("failed to render output JSON: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("monday-bundle-sign failed: {error}");
            ExitCode::FAILURE
        }
    }
}
