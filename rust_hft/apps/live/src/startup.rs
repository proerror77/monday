//! Prepare the live builder before adapter registration.
use super::Args;
use governance::attribution::{
    AttributionKind, AttributionMode, AttributionOutcome, RuntimeAttributionEvent,
};
use governance::runtime_bundle::RuntimeBundle;
use governance::SignedDeploymentEnvelope;
use hft_live::deployment_envelope::{
    decode_trusted_keys, resolve_initial_trading_mode, ActivationRequest, DeploymentIntake,
    DeploymentReservation, RuntimeAuditLog, RuntimeFeedbackLog, RuntimeNonceLedger,
    RuntimePolicyDocument, SystemConfigActivationAdapter,
};
use runtime::{ShardConfig, ShardStrategy, SystemBuilder, SystemConfig};
use tracing::info;

pub(super) fn prepare_startup(
    args: &Args,
) -> anyhow::Result<Option<(SystemBuilder, Option<PreparedDeployment>)>> {
    let (mut cfg, catalog) = SystemConfig::from_yaml_with_catalog(&args.config)
        .map_err(|error| anyhow::anyhow!("runtime configuration is required: {error}"))?;
    info!("成功載入配置檔案: {}", args.config);
    let (runtime_config_hash, risk_policy_hash) = deployment_hashes(&cfg)?;
    if args.deployment_hashes_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "runtime_config_hash": runtime_config_hash,
                "risk_policy_hash": risk_policy_hash,
            }))?
        );
        return Ok(None);
    }
    let activation =
        apply_deployment_if_present(args, &mut cfg, runtime_config_hash, risk_policy_hash)?;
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
    let initial_trading_mode = resolve_initial_trading_mode(
        args.initial_trading_mode.map(Into::into),
        activation.as_ref().map(|a| a.request.mode),
        &cfg,
    );
    info!(
        ?initial_trading_mode,
        "resolved initial post-reconciliation trading mode"
    );
    let mut builder = SystemBuilder::new(cfg).with_initial_trading_mode(initial_trading_mode);
    if let Some(catalog) = catalog {
        builder = builder.with_instrument_catalog(catalog);
    }
    let builder =
        if let (Some(shard_index), Some(shard_count)) = (args.shard_index, args.shard_count) {
            let strategy = ShardStrategy::from(args.shard_strategy.as_str());
            builder.with_sharding(ShardConfig::new(shard_index, shard_count, strategy))
        } else if args.shard_index.is_some() || args.shard_count.is_some() {
            return Err(anyhow::anyhow!(
                "--shard-index and --shard-count must be supplied together"
            ));
        } else {
            builder
        };
    Ok(Some((builder, activation)))
}

pub(super) fn deployment_hashes(config: &SystemConfig) -> anyhow::Result<(String, String)> {
    use sha2::{Digest, Sha256};

    let hashable = config.redacted_for_hash();
    let runtime = serde_json::to_vec(&serde_json::to_value(&hashable)?)?;
    let risk = serde_json::to_vec(&serde_json::to_value(&config.risk)?)?;
    Ok((
        hex::encode(Sha256::digest(runtime)),
        hex::encode(Sha256::digest(risk)),
    ))
}

pub(super) fn validate_startup_authority(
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

pub(super) struct PreparedDeployment {
    pub(super) request: ActivationRequest,
    pub(super) reservation: DeploymentReservation,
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

pub(super) fn append_activation_feedback(
    args: &Args,
    request: &ActivationRequest,
) -> anyhow::Result<()> {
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

pub(super) fn open_feedback_log(args: &Args) -> anyhow::Result<RuntimeFeedbackLog> {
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
