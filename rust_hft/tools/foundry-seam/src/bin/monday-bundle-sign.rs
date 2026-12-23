//! CLI entrypoint for standalone stateless Ed25519 signer `monday-bundle-sign`.

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use hft_foundry_seam::bundle_sign::{
    generate_keypair, seal_runtime_bundle, sign_deployment_envelope_file,
    verify_deployment_envelope_file, VerifyEnvelopeRequest,
};
use hft_foundry_seam::mev_bundle::{
    compile_v3_mev_shadow_bundle, verify_v3_mev_shadow_bundle, CompileV3MevBundleRequest,
};
use hft_foundry_seam::xs_policy_bundle::{
    compile_v3_xs_policy_bundle, CompileV3XsPolicyBundleRequest,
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
    /// Compile and offline-sign a MondayV3 CompileMandateToRustBundle JSON into a monday.mev_shadow_bundle.v1 artifact.
    CompileV3MevBundle {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        signing_key: PathBuf,
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 56)]
        chain_id: u64,
        #[arg(long, default_value_t = 2_592_000)]
        ttl_seconds: i64,
        #[arg(long)]
        principal_usd: Option<f64>,
        #[arg(long)]
        min_net_bps: Option<f64>,
        #[arg(long)]
        cex_fee_bps: Option<f64>,
        #[arg(long)]
        cex_slippage_bps: Option<f64>,
        #[arg(long)]
        max_cex_age_ms: Option<u64>,
        #[arg(long, default_value_t = false)]
        no_verify_crossed_ticks: bool,
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Verify a signed monday.mev_shadow_bundle.v1 JSON file offline against trusted Ed25519 keys.
    VerifyV3MevBundle {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        trusted_keys: PathBuf,
        #[arg(long)]
        now: Option<DateTime<Utc>>,
    },
    /// Deterministic offline materialization of MondayV3 CompileMandateToRustBundle + promoted PolicyBundleV1 + FrozenXsAllocatorPolicyV1 into sealed monday.runtime_bundle.v1 + SignedDeploymentEnvelope.
    CompileV3XsPolicyBundle {
        #[arg(long)]
        mandate_bundle: PathBuf,
        #[arg(long)]
        policy_bundle: PathBuf,
        #[arg(long)]
        allocator_policy: PathBuf,
        #[arg(long)]
        signing_key: PathBuf,
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        bundle_out: PathBuf,
        #[arg(long)]
        envelope_out: PathBuf,
        #[arg(long)]
        attestation_out: Option<PathBuf>,
        #[arg(long)]
        account_id: Option<String>,
        #[arg(long, default_value_t = 100.0)]
        max_order_size_qty: f64,
        #[arg(long, default_value_t = 2_592_000)]
        ttl_seconds: i64,
        #[arg(long, default_value_t = false)]
        cross_spread: bool,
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
        Commands::CompileV3MevBundle {
            input,
            signing_key,
            key_id,
            output,
            chain_id,
            ttl_seconds,
            principal_usd,
            min_net_bps,
            cex_fee_bps,
            cex_slippage_bps,
            max_cex_age_ms,
            no_verify_crossed_ticks,
            now,
        } => {
            let req = CompileV3MevBundleRequest {
                input_path: input,
                signing_key_path: signing_key,
                key_id,
                output_path: output,
                chain_id,
                ttl_seconds,
                principal_usd,
                min_net_bps,
                cex_fee_bps,
                cex_slippage_bps,
                max_cex_age_ms,
                verify_crossed_ticks: !no_verify_crossed_ticks,
                now: resolve_now(now),
            };
            let out = compile_v3_mev_shadow_bundle(&req)?;
            Ok(serde_json::to_value(out)?)
        }
        Commands::VerifyV3MevBundle {
            bundle,
            trusted_keys,
            now,
        } => {
            let out = verify_v3_mev_shadow_bundle(&bundle, &trusted_keys, resolve_now(now))?;
            Ok(serde_json::to_value(out)?)
        }
        Commands::CompileV3XsPolicyBundle {
            mandate_bundle,
            policy_bundle,
            allocator_policy,
            signing_key,
            key_id,
            bundle_out,
            envelope_out,
            attestation_out,
            account_id,
            max_order_size_qty,
            ttl_seconds,
            cross_spread,
            now,
        } => {
            let req = CompileV3XsPolicyBundleRequest {
                mandate_bundle_path: mandate_bundle,
                policy_bundle_path: policy_bundle,
                allocator_policy_path: allocator_policy,
                signing_key_path: signing_key,
                key_id,
                bundle_out_path: bundle_out,
                envelope_out_path: envelope_out,
                attestation_out_path: attestation_out,
                account_id,
                max_order_size_qty,
                ttl_seconds,
                cross_spread,
                now: resolve_now(now),
            };
            let out = compile_v3_xs_policy_bundle(&req)?;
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
