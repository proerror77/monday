use chrono::{DateTime, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use governance::attribution::{sign_runtime_attribution_event, RuntimeAttributionEvent};
use governance::runtime_bundle::{
    RuntimeArtifact, RuntimeBundle, RuntimeCosts, RuntimeGbdtWickStrategy, RuntimeXsPolicyStrategy,
    GBDT_WICK_EXPECTED_SYMBOL_COUNT, GBDT_WICK_REQUIRED_ANCHOR_SYMBOL,
};
use governance::{
    verify_envelope, AllowedIntentType, ApprovalClass, GovernanceError, RuntimeApprovalEvidence,
    RuntimeEnvelopePolicy, SignedDeploymentEnvelope, VerifiedDeploymentEnvelope,
};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IntakeError {
    #[error("deployment envelope rejected: {0}")]
    Domain(#[from] GovernanceError),
    #[error("runtime attribution rejected: {0}")]
    Attribution(#[from] governance::attribution::AttributionError),
    #[error("runtime is paused and cannot be resumed by a deployment envelope")]
    RuntimePaused,
    #[error("deployment must request exactly one paper, shadow, or live-small activation")]
    InvalidActivationIntent,
    #[error("deployment approval class does not authorize the requested activation")]
    ApprovalClassMismatch,
    #[error("deployment must request exactly one supported strategy artifact activation")]
    InvalidArtifactIntent,
    #[error("deployment instruments must be unique")]
    DuplicateInstrument,
    #[error("runtime nonce ledger already contains this nonce")]
    NonceReplay,
    #[error("runtime durable state failed: {0}")]
    DurableState(String),
    #[error("runtime activation adapter failed: {0}")]
    Activation(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivationMode {
    Paper,
    Shadow,
    LiveSmall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivationArtifact {
    ProbabilityReversal,
    Formula,
    FrozenModel,
    GbdtWick,
    XsPolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivationRequest {
    pub deployment_id: String,
    pub asset_revision_id: String,
    pub promotion_id: String,
    pub bundle_id: String,
    pub bundle_hash: String,
    pub account_id: String,
    pub venue: String,
    #[serde(default)]
    pub market: Option<String>,
    #[serde(default)]
    pub cex_execution_costs: Option<RuntimeCosts>,
    pub instruments: Vec<String>,
    pub artifact: ActivationArtifact,
    pub mode: ActivationMode,
    pub max_notional: f64,
    pub max_symbol_exposure: f64,
    pub max_order_size: f64,
    pub max_slippage_bps: f64,
}

pub const DEFAULT_SENTINEL_DRAWDOWN_STOP_PCT: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SentinelDrawdownThresholds {
    pub warn_pct: f64,
    pub degrade_pct: f64,
    pub stop_pct: f64,
    pub emergency_pct: f64,
}

/// Resolves Sentinel drawdown thresholds from the activated runtime risk policy and optional
/// explicit CLI override.
///
/// When a signed deployment is active, Sentinel aligns its stop and emergency ceilings with the
/// signed `SystemConfig.risk` `max_drawdown_pct` (for example, `15.0%` for Strategy B v2) so
/// default `5.0%` / `7.0%` thresholds never prematurely halt or emergency-cancel resting exits.
/// An explicit tighter CLI override is respected, while a looser CLI value is clamped to the
/// signed limit.
pub fn resolve_sentinel_drawdown_thresholds(
    config: &runtime::SystemConfig,
    has_signed_activation: bool,
    cli_stop_override_pct: Option<f64>,
) -> SentinelDrawdownThresholds {
    let valid_override = cli_stop_override_pct.filter(|v| v.is_finite() && *v > 0.0);
    if has_signed_activation {
        let signed_max_dd = config
            .risk
            .enhanced
            .as_ref()
            .map(|enhanced| enhanced.max_drawdown_pct)
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                let dd = config.risk.max_drawdown_pct;
                (dd.is_finite() && dd > 0.0).then_some(dd)
            });
        if let Some(signed_dd) = signed_max_dd {
            if let Some(cli_stop) = valid_override {
                if cli_stop < signed_dd {
                    return SentinelDrawdownThresholds {
                        warn_pct: cli_stop * 0.4,
                        degrade_pct: cli_stop * 0.6,
                        stop_pct: cli_stop,
                        emergency_pct: (cli_stop * 1.4).min(signed_dd),
                    };
                }
            }
            return SentinelDrawdownThresholds {
                warn_pct: signed_dd * 0.4,
                degrade_pct: signed_dd * 0.8,
                stop_pct: signed_dd,
                emergency_pct: signed_dd,
            };
        }
    }
    let stop_pct = valid_override.unwrap_or(DEFAULT_SENTINEL_DRAWDOWN_STOP_PCT);
    SentinelDrawdownThresholds {
        warn_pct: stop_pct * 0.4,
        degrade_pct: stop_pct * 0.6,
        stop_pct,
        emergency_pct: stop_pct * 1.4,
    }
}

/// Resolves the initial post-reconciliation trading mode from an optional CLI flag,
/// optional signed activation mode, and the effective `SystemConfig`.
///
/// - When `--initial-trading-mode` is omitted: defaults to `Normal` for Paper/Shadow so
///   unattended Paper soaks keep auto-starting, and defaults to `Paused` for `StartLiveSmall`
///   or real-money `Live` execution venues so live processes connect feeds, finish startup
///   reconciliation, expose `/health` & `/metrics.json`, and wait for explicit `ResumeTrading`.
/// - When explicitly supplied: honors the override (without weakening `StartLiveSmall`,
///   `SameClassAutoLiveSmall`, or `policy_document.runtime_paused` hard-locks).
pub fn resolve_initial_trading_mode(
    cli_override: Option<runtime::InitialTradingMode>,
    activation_mode: Option<ActivationMode>,
    config: &runtime::SystemConfig,
) -> runtime::InitialTradingMode {
    if let Some(explicit) = cli_override {
        return explicit;
    }
    let is_live_execution = matches!(activation_mode, Some(ActivationMode::LiveSmall))
        || (!config.quotes_only
            && config.venues.iter().any(|venue| {
                !venue.simulate_execution
                    && venue
                        .execution_mode
                        .as_deref()
                        .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
            }));
    if is_live_execution {
        runtime::InitialTradingMode::Paused
    } else {
        runtime::InitialTradingMode::Normal
    }
}

pub trait RuntimeActivationAdapter {
    fn activate(&mut self, request: &mut ActivationRequest) -> Result<(), String>;

    fn activate_at(
        &mut self,
        request: &mut ActivationRequest,
        _now: DateTime<Utc>,
    ) -> Result<(), String> {
        self.activate(request)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimePolicyDocument {
    pub account_id: String,
    pub venue: String,
    pub allowed_instruments: Vec<String>,
    pub allowed_intent_types: Vec<AllowedIntentType>,
    pub max_notional: f64,
    pub max_symbol_exposure: f64,
    pub max_order_size: f64,
    pub max_slippage_bps: f64,
    #[serde(default)]
    pub approvals: Vec<RuntimeApprovalEvidence>,
    #[serde(default)]
    pub runtime_paused: bool,
}

impl RuntimePolicyDocument {
    pub fn bind(
        &self,
        runtime_config_hash: impl Into<String>,
        risk_policy_hash: impl Into<String>,
    ) -> RuntimeEnvelopePolicy {
        RuntimeEnvelopePolicy {
            account_id: self.account_id.clone(),
            venue: self.venue.clone(),
            allowed_instruments: self.allowed_instruments.clone(),
            allowed_intent_types: self.allowed_intent_types.clone(),
            runtime_config_hash: runtime_config_hash.into(),
            risk_policy_hash: risk_policy_hash.into(),
            max_notional: self.max_notional,
            max_symbol_exposure: self.max_symbol_exposure,
            max_order_size: self.max_order_size,
            max_slippage_bps: self.max_slippage_bps,
            approvals: self.approvals.clone(),
        }
    }
}

pub fn decode_trusted_keys(
    encoded: BTreeMap<String, String>,
) -> Result<BTreeMap<String, VerifyingKey>, IntakeError> {
    encoded
        .into_iter()
        .map(|(key_id, value)| {
            let bytes = hex::decode(value).map_err(|error| {
                IntakeError::DurableState(format!("trusted key {key_id} is not hex: {error}"))
            })?;
            let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
                IntakeError::DurableState(format!(
                    "trusted key {key_id} must contain exactly 32 bytes"
                ))
            })?;
            let key = VerifyingKey::from_bytes(&bytes).map_err(|error| {
                IntakeError::DurableState(format!("trusted key {key_id} is invalid: {error}"))
            })?;
            Ok((key_id, key))
        })
        .collect()
}

pub struct SystemConfigActivationAdapter<'a> {
    config: &'a mut runtime::SystemConfig,
    bundle: RuntimeBundle,
    bundle_path: &'a Path,
    applied_modes: Vec<ActivationMode>,
}

impl<'a> SystemConfigActivationAdapter<'a> {
    pub fn new(
        config: &'a mut runtime::SystemConfig,
        bundle: RuntimeBundle,
        bundle_path: &'a Path,
    ) -> Self {
        Self {
            config,
            bundle,
            bundle_path,
            applied_modes: Vec::new(),
        }
    }

    pub fn applied_modes(&self) -> &[ActivationMode] {
        &self.applied_modes
    }
}

impl SystemConfigActivationAdapter<'_> {
    fn activate_with_timestamp(
        &mut self,
        request: &mut ActivationRequest,
        init_timestamp_ms: i64,
    ) -> Result<(), String> {
        let mut proposed = self.config.clone();
        let venue_matches = proposed
            .venues
            .iter()
            .enumerate()
            .filter(|(_, venue)| {
                venue.name.eq_ignore_ascii_case(&request.venue)
                    && venue.account_id.as_deref().unwrap_or(&venue.name) == request.account_id
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let [venue_index] = venue_matches.as_slice() else {
            return Err(
                "deployment account and venue must identify exactly one runtime venue".to_string(),
            );
        };
        validate_instrument_catalog(&proposed.venues[*venue_index], request)?;
        match request.mode {
            ActivationMode::Paper => {
                proposed.venues[*venue_index].execution_mode = Some("Paper".to_string());
                proposed.quotes_only = false;
            }
            ActivationMode::Shadow => {
                proposed.venues[*venue_index].execution_mode = Some("Paper".to_string());
                proposed.quotes_only = false;
            }
            ActivationMode::LiveSmall => {
                return Err(
                    "live-small activation is disabled until real-venue reconciliation, reduce-only exit, order-size, and slippage acceptance tests pass"
                        .to_string(),
                );
            }
        }
        apply_strategy_bundle(
            &mut proposed,
            request,
            &self.bundle,
            self.bundle_path,
            init_timestamp_ms,
        )?;
        request.market = match &self.bundle.artifact {
            RuntimeArtifact::CexFourStage { strategy } => {
                Some(strategy.market.as_str().to_string())
            }
            RuntimeArtifact::FrozenModel { strategy } => Some(strategy.program.market.clone()),
            RuntimeArtifact::GbdtWick { strategy } => Some(strategy.market.clone()),
            RuntimeArtifact::XsPolicy { strategy } => Some(strategy.market.clone()),
            _ => None,
        };
        *self.config = proposed;
        self.applied_modes.push(request.mode);
        Ok(())
    }
}

impl RuntimeActivationAdapter for SystemConfigActivationAdapter<'_> {
    fn activate(&mut self, request: &mut ActivationRequest) -> Result<(), String> {
        let now_ms = i64::try_from(hft_core::now_micros() / 1_000)
            .map_err(|_| "runtime startup clock overflowed i64 milliseconds".to_string())?;
        self.activate_with_timestamp(request, now_ms)
    }

    fn activate_at(
        &mut self,
        request: &mut ActivationRequest,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        self.activate_with_timestamp(request, now.timestamp_millis())
    }
}

fn validate_instrument_catalog(
    venue: &runtime::VenueConfig,
    request: &ActivationRequest,
) -> Result<(), String> {
    if venue.symbol_catalog.is_empty() {
        return Err("deployment venue has no governed instrument catalog".to_string());
    }
    for instrument in &request.instruments {
        let present = venue.symbol_catalog.iter().any(|entry| {
            entry
                .symbol()
                .is_some_and(|symbol| symbol.as_str() == instrument)
        });
        if !present {
            return Err(format!(
                "deployment instrument {instrument} is absent from the venue catalog"
            ));
        }
    }
    Ok(())
}

fn require_supported_cex_execution(costs: &RuntimeCosts) -> Result<(), String> {
    // Canonical opposite-side depth is not a supported CEX Paper/Shadow execution
    // contract. Non-zero funding still needs a point-in-time runtime funding feed
    // that can debit every research bucket deterministically.
    if costs.cross_spread {
        return Err("CEX Paper/Shadow does not support cross-spread execution".to_string());
    }
    if costs.funding_bps != 0.0 {
        return Err("CEX Paper/Shadow does not support non-zero funding costs".to_string());
    }
    Ok(())
}

fn bound_notional_by_sealed_capacity(
    notional: rust_decimal::Decimal,
    costs: &RuntimeCosts,
) -> Result<rust_decimal::Decimal, String> {
    if !costs.capacity_enabled() {
        return Ok(notional);
    }
    Ok(notional.min(positive_decimal(
        "sealed position_notional_usd",
        costs.position_notional_usd,
    )?))
}

fn apply_strategy_bundle(
    config: &mut runtime::SystemConfig,
    request: &mut ActivationRequest,
    bundle: &RuntimeBundle,
    bundle_path: &Path,
    init_timestamp_ms: i64,
) -> Result<(), String> {
    bundle.validate().map_err(|error| error.to_string())?;
    if bundle.bundle_id != request.bundle_id
        || bundle.bundle_hash != request.bundle_hash
        || bundle.candidate_id != request.asset_revision_id
    {
        return Err("strategy bundle does not match the deployment envelope".to_string());
    }

    let hard_notional = config.risk.global_notional_limit;
    let requested_notional = positive_decimal("max_notional", request.max_notional)?;
    let requested_symbol = positive_decimal("max_symbol_exposure", request.max_symbol_exposure)?;
    let requested_order_quantity = positive_decimal("max_order_size", request.max_order_size)?;
    let max_slippage_bps = integer_slippage_bps(request.max_slippage_bps)?;
    if hard_notional <= rust_decimal::Decimal::ZERO {
        return Err("runtime hard notional limit disables strategy activation".to_string());
    }
    let portfolio_notional = hard_notional.min(requested_notional);
    let mut total_notional = portfolio_notional.min(requested_symbol);
    let cex_contract = match (&request.artifact, &bundle.artifact) {
        (ActivationArtifact::Formula, RuntimeArtifact::CexFourStage { strategy }) => Some(
            strategy
                .runtime_contract()
                .map_err(|error| error.to_string())?,
        ),
        (ActivationArtifact::FrozenModel, RuntimeArtifact::FrozenModel { strategy }) => Some(
            strategy
                .runtime_contract()
                .map_err(|error| error.to_string())?,
        ),
        _ => None,
    };
    if let Some(contract) = cex_contract.as_ref() {
        require_supported_cex_execution(&contract.costs)?;
        total_notional = bound_notional_by_sealed_capacity(total_notional, &contract.costs)?;
        request.max_notional = total_notional
            .to_f64()
            .ok_or_else(|| "effective CEX notional cannot be represented at runtime".to_string())?;
        request.cex_execution_costs = Some(contract.costs.clone());
    } else {
        request.cex_execution_costs = None;
    }
    let symbols = request
        .instruments
        .iter()
        .map(hft_core::Symbol::new)
        .collect::<Vec<_>>();
    let strategy_name = request.bundle_id.clone();
    let risk_limits = runtime::StrategyRiskLimits {
        max_notional: total_notional,
        max_position: config.risk.global_position_limit,
        daily_loss_limit: config.risk.max_daily_loss,
        cooldown_ms: 100,
    };

    let _ = bundle_path;
    let (strategy, strategy_ids) = match (&request.artifact, &bundle.artifact) {
        (_, RuntimeArtifact::Onnx { .. }) => {
            return Err(
                "ONNX runtime activation is retired; deploy a FrozenModel or Formula bundle"
                    .to_string(),
            )
        }
        (
            ActivationArtifact::ProbabilityReversal,
            RuntimeArtifact::ProbabilityReversal { spec },
        ) => {
            if request.mode == ActivationMode::LiveSmall || request.venue != "POLYMARKET" {
                return Err("probability reversal is limited to Polymarket Paper/Shadow".into());
            }
            spec.validate().map_err(|error| error.to_string())?;
            let expected = spec
                .episodes
                .iter()
                .flat_map(|e| [e.up_token.clone(), e.down_token.clone()])
                .collect::<BTreeSet<_>>();
            if request.instruments.iter().cloned().collect::<BTreeSet<_>>() != expected {
                return Err("deployment instruments differ from fixed episode outcomes".into());
            }
            (
                runtime::RuntimeStrategyConfig {
                    name: strategy_name.clone(),
                    strategy_type: runtime::StrategyType::ProbabilityReversal,
                    symbols,
                    risk_limits,
                    params: runtime::StrategyParams::ProbabilityReversal {
                        spec: spec.clone(),
                        max_order_notional: total_notional,
                        max_order_quantity: requested_order_quantity,
                    },
                },
                vec![strategy_name.clone()],
            )
        }
        (ActivationArtifact::Formula, artifact) => {
            let (ast, target_position, signal_threshold, interval_ms, execution_contract) =
                match artifact {
                    RuntimeArtifact::Formula { ast } => (ast, false, 0.0, None, None),
                    RuntimeArtifact::CexFourStage { strategy } => {
                        let contract = cex_contract
                            .as_ref()
                            .expect("validated CEX runtime contract");
                        let execution_contract = cex_execution_contract(
                            config,
                            request,
                            strategy.venue.as_str(),
                            strategy.market.as_str(),
                            &strategy.symbol,
                            contract,
                        )?;
                        (
                            &strategy.executable_formula,
                            true,
                            contract.zero_epsilon,
                            Some(contract.observation_frequency_millis),
                            Some(execution_contract),
                        )
                    }
                    _ => {
                        return Err(
                            "deployment artifact intent does not match the strategy bundle"
                                .to_string(),
                        )
                    }
                };
            let ids = symbols
                .iter()
                .map(|symbol| format!("{strategy_name}:{}", symbol.as_str()))
                .collect();
            (
                runtime::RuntimeStrategyConfig {
                    name: strategy_name.clone(),
                    strategy_type: runtime::StrategyType::Formula,
                    symbols,
                    params: runtime::StrategyParams::Formula {
                        ast: ast.clone(),
                        max_order_notional: total_notional,
                        signal_threshold,
                        target_position,
                        evaluation_interval_millis: interval_ms,
                        execution_contract,
                    },
                    risk_limits,
                },
                ids,
            )
        }
        (ActivationArtifact::FrozenModel, RuntimeArtifact::FrozenModel { strategy }) => {
            let contract = cex_contract
                .as_ref()
                .expect("validated frozen runtime contract");
            let program = &strategy.program;
            let execution_contract = cex_execution_contract(
                config,
                request,
                &program.venue,
                &program.market,
                &program.symbol,
                contract,
            )?;
            let ids = symbols
                .iter()
                .map(|symbol| format!("{strategy_name}:{}", symbol.as_str()))
                .collect();
            (
                runtime::RuntimeStrategyConfig {
                    name: strategy_name.clone(),
                    strategy_type: runtime::StrategyType::FrozenModel,
                    symbols,
                    risk_limits,
                    params: runtime::StrategyParams::FrozenModel {
                        program: Box::new(program.clone()),
                        max_order_notional: total_notional,
                        execution_contract,
                    },
                },
                ids,
            )
        }
        (
            ActivationArtifact::FrozenModel | ActivationArtifact::GbdtWick,
            RuntimeArtifact::GbdtWick { strategy },
        ) => {
            if init_timestamp_ms <= 0 {
                return Err(
                    "GBDT wick deployment requires a positive UTC startup timestamp".to_string(),
                );
            }
            let target_venue =
                gbdt_wick_execution_contract(config, request, strategy, total_notional)?;
            request.artifact = ActivationArtifact::GbdtWick;
            let gbdt_symbols = strategy
                .symbols
                .iter()
                .map(hft_core::Symbol::new)
                .collect::<Vec<_>>();
            let precisions = strategy
                .symbol_precisions
                .iter()
                .map(|precision| runtime::GbdtWickSymbolPrecisionConfig {
                    symbol: precision.symbol.clone(),
                    tick_size: precision.tick_size,
                    qty_step: precision.qty_step,
                    min_order_qty: precision.min_order_qty,
                    min_notional_value: precision.min_notional_value,
                })
                .collect::<Vec<_>>();
            let gbdt_risk_limits = runtime::StrategyRiskLimits {
                max_notional: portfolio_notional,
                max_position: config.risk.global_position_limit,
                daily_loss_limit: config.risk.max_daily_loss,
                cooldown_ms: 100,
            };
            let micro_toxicity = strategy.micro_toxicity_guard.as_ref().map(|guard| {
                Box::new(runtime::GbdtWickMicroToxicityConfig {
                    guard: guard.guard_config(),
                    model: guard.model.clone(),
                })
            });
            let regime_sizing =
                strategy
                    .regime_sizing
                    .map(|policy| runtime::GbdtWickRegimeSizingConfig {
                        isolated_mult: policy.isolated_mult,
                        partial_sync_mult: policy.partial_sync_mult,
                        broad_sync_mult: policy.broad_sync_mult,
                    });
            let dual_depth_routing = strategy.dual_depth_routing.map(|routing| {
                runtime::GbdtWickDualDepthRoutingConfig {
                    secondary_depth_bps: routing.secondary_depth_bps,
                    allow_secondary_in_isolated: routing.allow_secondary_in_isolated,
                    allow_secondary_in_partial_sync: routing.allow_secondary_in_partial_sync,
                    allow_secondary_in_broad_sync: routing.allow_secondary_in_broad_sync,
                }
            });
            (
                runtime::RuntimeStrategyConfig {
                    name: strategy_name.clone(),
                    strategy_type: runtime::StrategyType::GbdtWick,
                    symbols: gbdt_symbols,
                    risk_limits: gbdt_risk_limits,
                    params: runtime::StrategyParams::GbdtWick {
                        ensemble: Box::new(strategy.model.clone()),
                        precisions,
                        initial_equity_usd: strategy.starting_balance_usd,
                        target_venue,
                        clock_interval_micros: None,
                        state_path: strategy.state_path.clone(),
                        init_timestamp_ms,
                        micro_toxicity,
                        regime_sizing,
                        dual_depth_routing,
                    },
                },
                vec![strategy_name.clone()],
            )
        }
        (ActivationArtifact::XsPolicy, RuntimeArtifact::XsPolicy { strategy }) => {
            let target_venue = xs_policy_execution_contract(config, request, strategy)?;
            let xs_symbols = strategy
                .symbols
                .iter()
                .map(hft_core::Symbol::new)
                .collect::<Vec<_>>();
            let precisions = strategy
                .symbol_precisions
                .iter()
                .map(|precision| runtime::GbdtWickSymbolPrecisionConfig {
                    symbol: precision.symbol.clone(),
                    tick_size: precision.tick_size,
                    qty_step: precision.qty_step,
                    min_order_qty: precision.min_order_qty,
                    min_notional_value: precision.min_notional_value,
                })
                .collect::<Vec<_>>();
            let xs_risk_limits = runtime::StrategyRiskLimits {
                max_notional: portfolio_notional,
                max_position: config.risk.global_position_limit,
                daily_loss_limit: config.risk.max_daily_loss,
                cooldown_ms: 100,
            };
            (
                runtime::RuntimeStrategyConfig {
                    name: strategy_name.clone(),
                    strategy_type: runtime::StrategyType::XsPolicy,
                    symbols: xs_symbols,
                    risk_limits: xs_risk_limits,
                    params: runtime::StrategyParams::XsPolicy {
                        policy: Box::new(strategy.policy.clone()),
                        precisions,
                        initial_equity_usd: strategy.starting_balance_usd,
                        target_venue,
                        cross_spread: strategy.cross_spread,
                        max_symbol_exposure: total_notional,
                        max_order_notional: total_notional,
                        max_portfolio_notional: Some(portfolio_notional),
                        max_order_quantity: Some(requested_order_quantity),
                        max_position_quantity: Some(
                            config
                                .risk
                                .enhanced
                                .as_ref()
                                .map(|e| e.max_position_per_symbol)
                                .filter(|d| *d > rust_decimal::Decimal::ZERO)
                                .map_or(config.risk.global_position_limit, |enh| {
                                    if config.risk.global_position_limit
                                        > rust_decimal::Decimal::ZERO
                                    {
                                        enh.min(config.risk.global_position_limit)
                                    } else {
                                        enh
                                    }
                                }),
                        )
                        .filter(|d| *d > rust_decimal::Decimal::ZERO),
                    },
                },
                vec![strategy_name.clone()],
            )
        }
        _ => {
            return Err("deployment artifact intent does not match the strategy bundle".to_string())
        }
    };

    let effective_global_notional = if matches!(
        request.artifact,
        ActivationArtifact::GbdtWick | ActivationArtifact::XsPolicy
    ) {
        portfolio_notional
    } else {
        total_notional
    };
    config.engine.intent_max_slippage_bps = Some(max_slippage_bps);
    config.engine.intent_max_order_notional = Some(total_notional);
    config.engine.intent_max_order_quantity = Some(requested_order_quantity);
    config.risk.global_notional_limit = effective_global_notional;
    config.venues.retain(|venue| {
        venue.name.eq_ignore_ascii_case(&request.venue)
            && venue.account_id.as_deref().unwrap_or(&venue.name) == request.account_id
    });
    config.risk.strategy_overrides.clear();
    config.strategy_accounts.clear();
    for strategy_id in strategy_ids {
        config.risk.strategy_overrides.insert(
            strategy_id.clone(),
            runtime::StrategyRiskOverride {
                max_position: Some(config.risk.global_position_limit),
                max_notional: Some(effective_global_notional),
                max_orders_per_second: Some(config.risk.max_orders_per_second),
                order_cooldown_ms: Some(100),
                staleness_threshold_us: Some(config.risk.staleness_threshold_us),
                max_daily_loss: Some(config.risk.max_daily_loss),
                aggressive_mode: Some(false),
                enhanced_overrides: None,
            },
        );
        config
            .strategy_accounts
            .insert(strategy_id, request.account_id.clone());
    }
    config.strategies = vec![strategy];
    Ok(())
}

fn cex_execution_contract(
    config: &mut runtime::SystemConfig,
    request: &ActivationRequest,
    expected_venue: &str,
    expected_market: &str,
    expected_symbol: &str,
    contract: &governance::runtime_bundle::RuntimeExecutionContract,
) -> Result<runtime::FormulaExecutionContract, String> {
    let [instrument] = request.instruments.as_slice() else {
        return Err("four-stage CEX deployment requires exactly one instrument".to_string());
    };
    let venue = config
        .venues
        .iter_mut()
        .find(|venue| {
            venue.name.eq_ignore_ascii_case(&request.venue)
                && venue.account_id.as_deref().unwrap_or(&venue.name) == request.account_id
        })
        .ok_or_else(|| {
            "four-stage CEX deployment has no exact runtime venue/account".to_string()
        })?;
    if !request.venue.eq_ignore_ascii_case(expected_venue)
        || instrument != expected_symbol
        || venue
            .inst_type
            .as_deref()
            .is_none_or(|market| !market.eq_ignore_ascii_case(expected_market))
    {
        return Err(
            "four-stage CEX bundle does not match the runtime venue, market, or instrument"
                .to_string(),
        );
    }
    if expected_market != "usdm"
        || !matches!(venue.venue_type, runtime::VenueType::Binance)
        || venue.rest.as_deref() != Some("https://fapi.binance.com")
        || venue.ws_public.as_deref() != Some("wss://fstream.binance.com/ws")
    {
        return Err(
                                "four-stage CEX Paper/Shadow requires Binance USD-M with canonical fapi and fstream endpoints"
                                    .to_string(),
                            );
    }
    let target_venue = match (
        expected_venue.to_ascii_lowercase().as_str(),
        expected_market.to_ascii_lowercase().as_str(),
    ) {
        ("binance", "spot") => hft_core::VenueId::BINANCE_SPOT,
        ("binance", "usdm") => hft_core::VenueId::BINANCE_FUTURES,
        _ => {
            return Err("frozen CEX model has no governed runtime venue for its market".to_string())
        }
    };
    venue.simulate_execution = true;
    let tick_size = contract
        .tick_size
        .parse::<rust_decimal::Decimal>()
        .map_err(|_| "sealed CEX tick size is invalid".to_string())?;
    let step_size = contract
        .step_size
        .parse::<rust_decimal::Decimal>()
        .map_err(|_| "sealed CEX step size is invalid".to_string())?;
    let min_notional = contract
        .min_notional
        .parse::<rust_decimal::Decimal>()
        .map_err(|_| "sealed CEX minimum notional is invalid".to_string())?;
    Ok(runtime::FormulaExecutionContract {
        venue: target_venue,
        venue_spec: ports::VenueSpec {
            name: target_venue.as_str().into(),
            tick_size: hft_core::Price(tick_size),
            lot_size: hft_core::Quantity(step_size),
            min_qty: hft_core::Quantity(step_size),
            max_quantity: None,
            min_notional,
            maker_fee_bps: None,
            taker_fee_bps: None,
            rate_limit: None,
        },
        cross_spread: contract.costs.cross_spread,
    })
}

fn xs_policy_execution_contract(
    config: &mut runtime::SystemConfig,
    request: &ActivationRequest,
    strategy: &RuntimeXsPolicyStrategy,
) -> Result<hft_core::VenueId, String> {
    if !matches!(request.mode, ActivationMode::Paper | ActivationMode::Shadow) {
        return Err(
            "XS allocator policy strategy is limited to Bybit Linear or Binance USD-M Paper/Shadow"
                .to_string(),
        );
    }
    strategy.validate().map_err(|error| error.to_string())?;

    let target_venue = match (strategy.venue.as_str(), strategy.market.as_str()) {
        ("bybit", "linear") => {
            if !request.venue.eq_ignore_ascii_case("bybit") {
                return Err(
                    "XS allocator policy deployment requires venue 'bybit' and market 'linear'"
                        .to_string(),
                );
            }
            hft_core::VenueId::BYBIT_LINEAR
        }
        ("binance", "usdm") => {
            if !request.venue.eq_ignore_ascii_case("binance") {
                return Err(
                    "XS allocator policy deployment requires venue 'binance' and market 'usdm'"
                        .to_string(),
                );
            }
            hft_core::VenueId::BINANCE_FUTURES
        }
        _ => {
            return Err(
                "XS allocator policy deployment requires venue/market ('bybit', 'linear') or ('binance', 'usdm')"
                    .to_string(),
            );
        }
    };

    let requested_set = request
        .instruments
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let expected_set = strategy
        .symbols
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if request.instruments.len() != strategy.symbols.len()
        || requested_set != expected_set
        || !requested_set.contains(GBDT_WICK_REQUIRED_ANCHOR_SYMBOL)
    {
        return Err(
            "XS allocator policy deployment instruments must match the exact bundle universe including BTCUSDT"
                .to_string(),
        );
    }

    let venue = config
        .venues
        .iter_mut()
        .find(|venue| {
            venue.name.eq_ignore_ascii_case(&request.venue)
                && venue.account_id.as_deref().unwrap_or(&venue.name) == request.account_id
        })
        .ok_or_else(|| {
            "XS allocator policy deployment has no exact runtime venue/account".to_string()
        })?;

    match target_venue {
        hft_core::VenueId::BYBIT_LINEAR => {
            if !matches!(venue.venue_type, runtime::VenueType::Bybit)
                || venue.inst_type.as_deref() != Some("linear")
                || venue.rest.as_deref() != Some("https://api.bybit.com")
                || venue.ws_public.as_deref() != Some("wss://stream.bybit.com/v5/public/linear")
            {
                return Err(
                    "XS allocator policy Paper/Shadow requires Bybit Linear with canonical https://api.bybit.com and wss://stream.bybit.com/v5/public/linear endpoints"
                        .to_string(),
                );
            }
        }
        hft_core::VenueId::BINANCE_FUTURES => {
            if !matches!(venue.venue_type, runtime::VenueType::Binance)
                || venue.inst_type.as_deref() != Some("usdm")
                || venue.rest.as_deref() != Some("https://fapi.binance.com")
                || venue.ws_public.as_deref() != Some("wss://fstream.binance.com/ws")
            {
                return Err(
                    "XS allocator policy Paper/Shadow requires Binance USD-M with canonical https://fapi.binance.com and wss://fstream.binance.com/ws endpoints"
                        .to_string(),
                );
            }
        }
        _ => {
            return Err("unsupported XS allocator policy target venue".to_string());
        }
    }

    for symbol in &strategy.symbols {
        let present = venue
            .symbol_catalog
            .iter()
            .any(|entry| entry.symbol().is_some_and(|s| s.as_str() == symbol));
        if !present {
            return Err(format!(
                "XS allocator policy symbol {symbol} is absent from the venue symbol catalog"
            ));
        }
    }

    let mut uses_ts_z_168h = false;
    let mut uses_ret_168h = false;
    for raw in &strategy.policy.feature_names {
        let parsed = governance::runtime_bundle::XsRuntimeFeature::parse(raw)
            .map_err(|error| format!("invalid XS allocator policy feature '{raw}': {error}"))?;
        if let governance::runtime_bundle::XsRuntimeFeature::Factor { norm, signal } = parsed {
            use governance::runtime_bundle::{XsFactorSignal, XsFeatureNorm};
            if matches!(norm, XsFeatureNorm::TimeSeriesZ168h) {
                uses_ts_z_168h = true;
            }
            if matches!(signal, XsFactorSignal::LogRet168h) {
                uses_ret_168h = true;
            }
            let requires_peer_feed = matches!(
                signal,
                XsFactorSignal::XVenueFundingSpreadBps
                    | XsFactorSignal::XVenuePriceDevBps
                    | XsFactorSignal::SpotPerpBasisBps
                    | XsFactorSignal::XVenueLeadLagBps
                    | XsFactorSignal::XVenueLiqImbalance
                    | XsFactorSignal::FundingIntervalMismatchHours
            );
            if requires_peer_feed {
                return Err(format!(
                    "XS allocator policy feature '{raw}' requires a secondary peer/spot reference stream unavailable in single-venue envelope activation"
                ));
            }
            let requires_ticker_meta = matches!(
                signal,
                XsFactorSignal::FundLastBps
                    | XsFactorSignal::FundCum24h
                    | XsFactorSignal::FundCum72h
                    | XsFactorSignal::PremBps
                    | XsFactorSignal::PremMa24h
                    | XsFactorSignal::PremDiff24h
                    | XsFactorSignal::OiRet4h
                    | XsFactorSignal::OiRet24h
                    | XsFactorSignal::OiRet72h
                    | XsFactorSignal::OiXRet24h
            );
            if requires_ticker_meta && target_venue != hft_core::VenueId::BYBIT_LINEAR {
                return Err(format!(
                    "XS allocator policy feature '{raw}' requires Bybit Linear tickers stream (OI, funding, or mark-index premium)"
                ));
            }
        }
    }

    let raw_lookback_hours: u64 = if uses_ret_168h { 168 } else { 72 };
    let ts_history_hours: u64 = if uses_ts_z_168h { 168 } else { 0 };
    let required_warmup_bars: u64 = (raw_lookback_hours + ts_history_hours) * 60 + 5;

    venue.simulate_execution = true;
    venue.execution_mode = Some("Paper".to_string());

    let mut data_map = venue
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    data_map.insert(
        serde_yaml::Value::String("subscribe_kline_1m".to_string()),
        serde_yaml::Value::Bool(true),
    );
    if target_venue == hft_core::VenueId::BYBIT_LINEAR {
        data_map.insert(
            serde_yaml::Value::String("subscribe_tickers".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    let existing_warmup = data_map
        .get(serde_yaml::Value::String(
            "warmup_kline_1m_bars".to_string(),
        ))
        .and_then(serde_yaml::Value::as_u64)
        .unwrap_or(0);
    data_map.insert(
        serde_yaml::Value::String("warmup_kline_1m_bars".to_string()),
        serde_yaml::Value::Number(existing_warmup.max(required_warmup_bars).into()),
    );
    let existing_depth = data_map
        .get(serde_yaml::Value::String("depth_levels".to_string()))
        .and_then(serde_yaml::Value::as_u64)
        .unwrap_or(0);
    data_map.insert(
        serde_yaml::Value::String("depth_levels".to_string()),
        serde_yaml::Value::Number(existing_depth.max(1).into()),
    );
    venue.data_config = Some(serde_yaml::Value::Mapping(data_map));

    let mut exec_map = venue
        .execution_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    if let Some(existing_mode) =
        exec_map.get(serde_yaml::Value::String("simulation_mode".to_string()))
    {
        let valid_mode = existing_mode
            .as_str()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("trade_through"));
        if !valid_mode {
            return Err(
                "XS allocator policy Paper/Shadow requires execution_config.simulation_mode 'trade_through'"
                    .to_string(),
            );
        }
    }
    if target_venue == hft_core::VenueId::BINANCE_FUTURES {
        for field in ["market", "market_type"] {
            if let Some(existing) = exec_map.get(serde_yaml::Value::String(field.to_string())) {
                let valid = existing.as_str().is_some_and(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "usdm" | "usd-m" | "usd_m" | "binance_usdm" | "binance-usdm"
                    )
                });
                if !valid {
                    return Err(format!(
                        "XS allocator policy Binance USD-M venue execution_config.{field} must select usdm"
                    ));
                }
            }
        }
        exec_map.insert(
            serde_yaml::Value::String("market".to_string()),
            serde_yaml::Value::String("usdm".to_string()),
        );
    }
    let mut trade_through = match exec_map
        .get(serde_yaml::Value::String("trade_through".to_string()))
    {
        Some(existing) => {
            serde_yaml::from_value::<runtime::TradeThroughPaperConfig>(existing.clone())
                .map_err(|error| format!("invalid venue execution_config.trade_through: {error}"))?
        }
        None => runtime::TradeThroughPaperConfig::default(),
    };
    trade_through.post_only_reject_on_cross = true;
    trade_through.strict_trade_through = true;
    trade_through.symbol_qty_steps.clear();
    for precision in &strategy.symbol_precisions {
        let step = rust_decimal::Decimal::from_f64(precision.qty_step)
            .filter(|d| *d > rust_decimal::Decimal::ZERO)
            .map(|d| d.normalize())
            .ok_or_else(|| {
                format!(
                    "deployment symbol_precisions.qty_step={} for {} must be positive and representable",
                    precision.qty_step, precision.symbol
                )
            })?;
        trade_through
            .symbol_qty_steps
            .insert(hft_core::Symbol::new(&precision.symbol), step);
    }
    trade_through
        .validate()
        .map_err(|error| format!("invalid TradeThroughPaperConfig: {error}"))?;
    exec_map.insert(
        serde_yaml::Value::String("simulation_mode".to_string()),
        serde_yaml::Value::String("trade_through".to_string()),
    );
    exec_map.insert(
        serde_yaml::Value::String("trade_through".to_string()),
        serde_yaml::to_value(&trade_through)
            .map_err(|error| format!("failed to serialize TradeThroughPaperConfig: {error}"))?,
    );
    venue.execution_config = Some(serde_yaml::Value::Mapping(exec_map));

    let starting_balance = positive_decimal("starting_balance_usd", strategy.starting_balance_usd)?;
    config.risk.starting_balance = Some(starting_balance);
    if let Some(enhanced) = config.risk.enhanced.as_mut() {
        enhanced.starting_balance = Some(starting_balance);
    }

    Ok(target_venue)
}

fn gbdt_wick_execution_contract(
    config: &mut runtime::SystemConfig,
    request: &ActivationRequest,
    strategy: &RuntimeGbdtWickStrategy,
    symbol_notional: rust_decimal::Decimal,
) -> Result<hft_core::VenueId, String> {
    if !matches!(request.mode, ActivationMode::Paper | ActivationMode::Shadow) {
        return Err(
            "GBDT wick strategy is limited to Bybit Linear or Binance USD-M Paper/Shadow"
                .to_string(),
        );
    }
    strategy.validate().map_err(|error| error.to_string())?;

    let target_venue = match (strategy.venue.as_str(), strategy.market.as_str()) {
        ("bybit", "linear") => {
            if !request.venue.eq_ignore_ascii_case("bybit") {
                return Err(
                    "GBDT wick deployment requires venue 'bybit' and market 'linear'".to_string(),
                );
            }
            hft_core::VenueId::BYBIT_LINEAR
        }
        ("binance", "usdm") => {
            if !request.venue.eq_ignore_ascii_case("binance") {
                return Err(
                    "GBDT wick deployment requires venue 'binance' and market 'usdm'".to_string(),
                );
            }
            hft_core::VenueId::BINANCE_FUTURES
        }
        _ => {
            return Err(
                "GBDT wick deployment requires venue/market ('bybit', 'linear') or ('binance', 'usdm')"
                    .to_string(),
            );
        }
    };
    verify_frozen_gbdt_wick_contract(strategy, target_venue)?;

    let requested_set = request
        .instruments
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let expected_set = strategy
        .symbols
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if request.instruments.len() != GBDT_WICK_EXPECTED_SYMBOL_COUNT
        || requested_set.len() != GBDT_WICK_EXPECTED_SYMBOL_COUNT
        || requested_set != expected_set
        || !requested_set.contains(GBDT_WICK_REQUIRED_ANCHOR_SYMBOL)
    {
        return Err(
            "GBDT wick deployment instruments must match the exact 36-symbol bundle universe including BTCUSDT"
                .to_string(),
        );
    }

    let venue = config
        .venues
        .iter_mut()
        .find(|venue| {
            venue.name.eq_ignore_ascii_case(&request.venue)
                && venue.account_id.as_deref().unwrap_or(&venue.name) == request.account_id
        })
        .ok_or_else(|| "GBDT wick deployment has no exact runtime venue/account".to_string())?;

    match target_venue {
        hft_core::VenueId::BYBIT_LINEAR => {
            if !matches!(venue.venue_type, runtime::VenueType::Bybit)
                || venue.inst_type.as_deref() != Some("linear")
                || venue.rest.as_deref() != Some("https://api.bybit.com")
                || venue.ws_public.as_deref() != Some("wss://stream.bybit.com/v5/public/linear")
            {
                return Err(
                    "GBDT wick Paper/Shadow requires Bybit Linear with canonical https://api.bybit.com and wss://stream.bybit.com/v5/public/linear endpoints"
                        .to_string(),
                );
            }
        }
        hft_core::VenueId::BINANCE_FUTURES => {
            if !matches!(venue.venue_type, runtime::VenueType::Binance)
                || venue.inst_type.as_deref() != Some("usdm")
                || venue.rest.as_deref() != Some("https://fapi.binance.com")
                || venue.ws_public.as_deref() != Some("wss://fstream.binance.com/ws")
            {
                return Err(
                    "GBDT wick Paper/Shadow requires Binance USD-M with canonical https://fapi.binance.com and wss://fstream.binance.com/ws endpoints"
                        .to_string(),
                );
            }
        }
        _ => {
            return Err("unsupported GBDT wick target venue".to_string());
        }
    }

    for symbol in &strategy.symbols {
        let present = venue
            .symbol_catalog
            .iter()
            .any(|entry| entry.symbol().is_some_and(|s| s.as_str() == symbol));
        if !present {
            return Err(format!(
                "GBDT wick symbol {symbol} is absent from the venue symbol catalog"
            ));
        }
    }

    venue.simulate_execution = true;
    venue.execution_mode = Some("Paper".to_string());

    let mut data_map = venue
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    data_map.insert(
        serde_yaml::Value::String("subscribe_kline_1m".to_string()),
        serde_yaml::Value::Bool(true),
    );
    data_map.insert(
        serde_yaml::Value::String("warmup_kline_1m_bars".to_string()),
        serde_yaml::Value::Number(1500u64.into()),
    );
    data_map.insert(
        serde_yaml::Value::String("depth_levels".to_string()),
        serde_yaml::Value::Number(1u64.into()),
    );
    if strategy.micro_toxicity_guard.is_some() && target_venue == hft_core::VenueId::BYBIT_LINEAR {
        data_map.insert(
            serde_yaml::Value::String("subscribe_liquidations".to_string()),
            serde_yaml::Value::Bool(true),
        );
        data_map.insert(
            serde_yaml::Value::String("subscribe_tickers".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    venue.data_config = Some(serde_yaml::Value::Mapping(data_map));

    let mut exec_map = venue
        .execution_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    if target_venue == hft_core::VenueId::BINANCE_FUTURES {
        for field in ["market", "market_type"] {
            if let Some(existing) = exec_map.get(serde_yaml::Value::String(field.to_string())) {
                let valid = existing.as_str().is_some_and(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "usdm" | "usd-m" | "usd_m" | "binance_usdm" | "binance-usdm"
                    )
                });
                if !valid {
                    return Err(format!(
                        "GBDT wick Binance USD-M venue execution_config.{field} must select usdm"
                    ));
                }
            }
        }
        exec_map.insert(
            serde_yaml::Value::String("market".to_string()),
            serde_yaml::Value::String("usdm".to_string()),
        );
    }
    let mut trade_through = match exec_map
        .get(serde_yaml::Value::String("trade_through".to_string()))
    {
        Some(existing) => {
            serde_yaml::from_value::<runtime::TradeThroughPaperConfig>(existing.clone())
                .map_err(|error| format!("invalid venue execution_config.trade_through: {error}"))?
        }
        None => runtime::TradeThroughPaperConfig::default(),
    };
    // Bundle-governed baseline parameters remain authoritative; opt-in local stress parameters
    // (fill_model, tp_queue_ahead_usd, min_partial_fill_notional_usd, burst_*, feed_lag_delay_multiplier,
    // max_burst_extra_delay_ms) survive from local runtime YAML.
    trade_through.fill_delay_ms = strategy.fill_delay_ms;
    trade_through.cancel_delay_ms = strategy.cancel_delay_ms;
    trade_through.post_only_reject_on_cross = true;
    trade_through.strict_trade_through = true;
    trade_through.maker_fee_bps = non_negative_decimal("maker_fee_bps", strategy.maker_fee_bps)?;
    trade_through.taker_fee_bps = non_negative_decimal("taker_fee_bps", strategy.taker_fee_bps)?;
    trade_through.symbol_qty_steps.clear();
    for precision in &strategy.symbol_precisions {
        let step = rust_decimal::Decimal::from_f64(precision.qty_step)
            .filter(|d| *d > rust_decimal::Decimal::ZERO)
            .map(|d| d.normalize())
            .ok_or_else(|| {
                format!(
                    "deployment symbol_precisions.qty_step={} for {} must be positive and representable",
                    precision.qty_step, precision.symbol
                )
            })?;
        trade_through
            .symbol_qty_steps
            .insert(hft_core::Symbol::new(&precision.symbol), step);
    }
    exec_map.insert(
        serde_yaml::Value::String("simulation_mode".to_string()),
        serde_yaml::Value::String("trade_through".to_string()),
    );
    exec_map.insert(
        serde_yaml::Value::String("trade_through".to_string()),
        serde_yaml::to_value(&trade_through)
            .map_err(|error| format!("failed to serialize TradeThroughPaperConfig: {error}"))?,
    );
    venue.execution_config = Some(serde_yaml::Value::Mapping(exec_map));

    let starting_balance = positive_decimal("starting_balance_usd", strategy.starting_balance_usd)?;
    let daily_kill_loss_usd = positive_decimal(
        "daily_kill_switch_usd",
        strategy.starting_balance_usd * (strategy.daily_kill_switch_pct.abs() / 100.0),
    )?;
    // Separate passive resting PostOnly bid budget (up to 36 symbols * slot notional = $9,000,
    // or 2x = $18,000 when dual-depth {120, 200}bp rests two bids per symbol during BroadSync)
    // from filled-position caps (max_concurrent = 4, global_notional_limit = $1,000).
    let max_resting_depths_per_symbol = if strategy.dual_depth_routing.is_some() {
        2usize
    } else {
        1usize
    };
    let passive_bid_budget = symbol_notional
        .checked_mul(rust_decimal::Decimal::from(
            strategy
                .symbols
                .len()
                .saturating_mul(max_resting_depths_per_symbol),
        ))
        .ok_or_else(|| "GBDT wick passive pending order notional overflowed".to_string())?;
    config.risk.starting_balance = Some(starting_balance);
    config.risk.max_concurrent_positions = Some(strategy.max_concurrent);
    config.risk.max_pending_order_notional = Some(passive_bid_budget);
    config.risk.max_daily_loss = daily_kill_loss_usd;
    config.risk.max_drawdown_pct = strategy.emergency_max_dd_halt_pct;
    let enhanced = config.risk.enhanced.get_or_insert_with(Default::default);
    enhanced.starting_balance = Some(starting_balance);
    enhanced.max_concurrent_positions = Some(strategy.max_concurrent);
    enhanced.max_pending_order_notional = Some(passive_bid_budget);
    enhanced.cb_recovery_time_minutes = strategy.cb_cooldown_minutes;
    enhanced.max_daily_loss = daily_kill_loss_usd;
    enhanced.max_drawdown_pct = strategy.emergency_max_dd_halt_pct;
    enhanced.cb_daily_loss_threshold = daily_kill_loss_usd;
    enhanced.cb_drawdown_threshold = strategy.emergency_max_dd_halt_pct;
    enhanced.circuit_breaker_enabled = true;

    Ok(target_venue)
}

fn verify_frozen_gbdt_wick_contract(
    strategy: &RuntimeGbdtWickStrategy,
    target_venue: hft_core::VenueId,
) -> Result<(), String> {
    let check_f64 = |name: &str, actual: f64, expected: f64| -> Result<(), String> {
        if !actual.is_finite() || (actual - expected).abs() > 1e-12 {
            return Err(format!(
                "GBDT wick bundle {name}={actual} does not match frozen runtime value {expected}"
            ));
        }
        Ok(())
    };
    check_f64("depth_bps", strategy.depth_bps, 200.0)?;
    check_f64("catastrophic_sl_bps", strategy.catastrophic_sl_bps, 800.0)?;
    if strategy.max_concurrent != 4 {
        return Err(format!(
            "GBDT wick bundle max_concurrent={} does not match frozen runtime value 4",
            strategy.max_concurrent
        ));
    }
    if strategy.max_per_symbol != 1 {
        return Err(format!(
            "GBDT wick bundle max_per_symbol={} does not match frozen runtime value 1",
            strategy.max_per_symbol
        ));
    }
    if strategy.cb_cooldown_minutes != 60 {
        return Err(format!(
            "GBDT wick bundle cb_cooldown_minutes={} does not match frozen runtime value 60",
            strategy.cb_cooldown_minutes
        ));
    }
    if strategy.ttl_minutes != 60 {
        return Err(format!(
            "GBDT wick bundle ttl_minutes={} does not match frozen runtime value 60",
            strategy.ttl_minutes
        ));
    }
    if strategy.grace_window_ms != 1500 {
        return Err(format!(
            "GBDT wick bundle grace_window_ms={} does not match frozen runtime value 1500",
            strategy.grace_window_ms
        ));
    }
    check_f64("ttl_slippage_bps", strategy.ttl_slippage_bps, 100.0)?;
    check_f64("sl_slippage_bps", strategy.sl_slippage_bps, 150.0)?;
    if strategy.ioc_retry_max != 3 {
        return Err(format!(
            "GBDT wick bundle ioc_retry_max={} does not match frozen runtime value 3",
            strategy.ioc_retry_max
        ));
    }
    if strategy.ioc_retry_interval_ms != 500 {
        return Err(format!(
            "GBDT wick bundle ioc_retry_interval_ms={} does not match frozen runtime value 500",
            strategy.ioc_retry_interval_ms
        ));
    }
    check_f64("ioc_retry_widen_bps", strategy.ioc_retry_widen_bps, 50.0)?;
    check_f64("ioc_slippage_cap_bps", strategy.ioc_slippage_cap_bps, 250.0)?;
    check_f64(
        "tp_post_only_fallback_slippage_bps",
        strategy.tp_post_only_fallback_slippage_bps,
        50.0,
    )?;
    check_f64(
        "daily_kill_switch_pct",
        strategy.daily_kill_switch_pct,
        -5.0,
    )?;
    check_f64(
        "emergency_max_dd_halt_pct",
        strategy.emergency_max_dd_halt_pct,
        15.0,
    )?;
    check_f64(
        "under_alloc_warn_ratio",
        strategy.under_alloc_warn_ratio,
        0.60,
    )?;
    let expected_taker_fee_bps = match target_venue {
        hft_core::VenueId::BYBIT_LINEAR => 5.5,
        hft_core::VenueId::BINANCE_FUTURES => 5.0,
        _ => return Err(format!("unsupported GBDT wick target venue {target_venue}")),
    };
    check_f64("maker_fee_bps", strategy.maker_fee_bps, 2.0)?;
    check_f64(
        "taker_fee_bps",
        strategy.taker_fee_bps,
        expected_taker_fee_bps,
    )?;
    check_f64("funding_bps", strategy.funding_bps, 0.0)?;
    Ok(())
}

fn non_negative_decimal(name: &str, value: f64) -> Result<rust_decimal::Decimal, String> {
    let value = rust_decimal::Decimal::from_f64_retain(value)
        .ok_or_else(|| format!("deployment {name} cannot be represented exactly enough"))?;
    if value < rust_decimal::Decimal::ZERO {
        return Err(format!("deployment {name} must be non-negative"));
    }
    Ok(value)
}

fn positive_decimal(name: &str, value: f64) -> Result<rust_decimal::Decimal, String> {
    let value = rust_decimal::Decimal::from_f64_retain(value)
        .ok_or_else(|| format!("deployment {name} cannot be represented exactly enough"))?;
    if value <= rust_decimal::Decimal::ZERO {
        return Err(format!("deployment {name} must be positive"));
    }
    Ok(value)
}

fn integer_slippage_bps(value: f64) -> Result<i32, String> {
    if !value.is_finite() || value.trunc() != value || !(1.0..=10_000.0).contains(&value) {
        return Err(
            "deployment max_slippage_bps must be a finite integer in 1..=10000".to_string(),
        );
    }
    Ok(value as i32)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NonceRecord {
    nonce: String,
    deployment_id: String,
    accepted_at: DateTime<Utc>,
}

pub struct RuntimeNonceLedger {
    file: File,
    consumed: BTreeSet<String>,
}

impl RuntimeNonceLedger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IntakeError> {
        let path = path.as_ref().to_path_buf();
        ensure_parent(&path)?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(durable_error)?;
        fs4::FileExt::lock(&file).map_err(durable_error)?;
        file.seek(SeekFrom::Start(0)).map_err(durable_error)?;
        let mut consumed = BTreeSet::new();
        for (line_number, line) in BufReader::new(&mut file).lines().enumerate() {
            let line = line.map_err(durable_error)?;
            if line.trim().is_empty() {
                continue;
            }
            let record: NonceRecord = serde_json::from_str(&line).map_err(|error| {
                IntakeError::DurableState(format!(
                    "nonce ledger line {} is invalid: {error}",
                    line_number + 1
                ))
            })?;
            if !consumed.insert(record.nonce) {
                return Err(IntakeError::DurableState(
                    "nonce ledger contains a duplicate record".to_string(),
                ));
            }
        }
        file.seek(SeekFrom::End(0)).map_err(durable_error)?;
        Ok(Self { file, consumed })
    }

    pub fn contains(&self, nonce: &str) -> bool {
        self.consumed.contains(nonce)
    }

    fn consume(
        &mut self,
        nonce: &str,
        deployment_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), IntakeError> {
        if self.contains(nonce) {
            return Err(IntakeError::NonceReplay);
        }
        let record = NonceRecord {
            nonce: nonce.to_string(),
            deployment_id: deployment_id.to_string(),
            accepted_at: at,
        };
        let mut bytes = serde_json::to_vec(&record)
            .map_err(|error| IntakeError::DurableState(error.to_string()))?;
        bytes.push(b'\n');
        self.file.write_all(&bytes).map_err(durable_error)?;
        self.file.sync_data().map_err(durable_error)?;
        self.consumed.insert(nonce.to_string());
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeAuditEvent {
    pub deployment_id: String,
    pub phase: String,
    pub result: String,
    pub reason: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

pub struct RuntimeAuditLog {
    path: PathBuf,
}

pub struct RuntimeFeedbackLog {
    path: PathBuf,
    key_id: String,
    signing_key: SigningKey,
}

impl RuntimeFeedbackLog {
    pub fn open(
        path: impl AsRef<Path>,
        key_id: impl Into<String>,
        signing_key: SigningKey,
    ) -> Result<Self, IntakeError> {
        let path = path.as_ref().to_path_buf();
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(IntakeError::DurableState(
                "runtime feedback key id cannot be empty".to_string(),
            ));
        }
        ensure_parent(&path)?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(durable_error)?;
        Ok(Self {
            path,
            key_id,
            signing_key,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn sign_ndjson_line(
        &self,
        event: &RuntimeAttributionEvent,
    ) -> Result<Vec<u8>, IntakeError> {
        let signed =
            sign_runtime_attribution_event(event.clone(), self.key_id.clone(), &self.signing_key)?;
        let mut bytes = serde_json::to_vec(&signed)
            .map_err(|error| IntakeError::DurableState(error.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub fn append(&mut self, event: &RuntimeAttributionEvent) -> Result<(), IntakeError> {
        let bytes = self.sign_ndjson_line(event)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(durable_error)?;
        file.write_all(&bytes).map_err(durable_error)?;
        file.sync_data().map_err(durable_error)
    }
}

impl RuntimeAuditLog {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IntakeError> {
        let path = path.as_ref().to_path_buf();
        ensure_parent(&path)?;
        Ok(Self { path })
    }

    pub fn append(&mut self, event: &RuntimeAuditEvent) -> Result<(), IntakeError> {
        let mut bytes = serde_json::to_vec(event)
            .map_err(|error| IntakeError::DurableState(error.to_string()))?;
        bytes.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(durable_error)?;
        file.write_all(&bytes).map_err(durable_error)?;
        file.sync_data().map_err(durable_error)
    }
}

pub struct DeploymentIntake<'a, A> {
    trusted_keys: &'a BTreeMap<String, VerifyingKey>,
    policy: &'a RuntimeEnvelopePolicy,
    runtime_paused: bool,
    ledger: RuntimeNonceLedger,
    audit: RuntimeAuditLog,
    adapter: &'a mut A,
}

pub struct DeploymentReservation {
    nonce: String,
    deployment_id: String,
    ledger: Option<RuntimeNonceLedger>,
    audit: RuntimeAuditLog,
}

impl DeploymentReservation {
    pub fn commit_configuration(&mut self, at: DateTime<Utc>) -> Result<(), IntakeError> {
        let ledger = self.ledger.as_mut().ok_or_else(|| {
            IntakeError::DurableState("deployment reservation was already committed".to_string())
        })?;
        ledger.consume(&self.nonce, &self.deployment_id, at)?;
        self.ledger.take();
        self.audit.append(&RuntimeAuditEvent {
            deployment_id: self.deployment_id.clone(),
            phase: "configuration".to_string(),
            result: "prepared".to_string(),
            reason: None,
            recorded_at: at,
        })
    }

    pub fn record_startup_failed(
        &mut self,
        at: DateTime<Utc>,
        reason: impl Into<String>,
    ) -> Result<(), IntakeError> {
        self.audit.append(&RuntimeAuditEvent {
            deployment_id: self.deployment_id.clone(),
            phase: "startup".to_string(),
            result: "failed".to_string(),
            reason: Some(reason.into()),
            recorded_at: at,
        })
    }

    pub fn record_activated(&mut self, at: DateTime<Utc>) -> Result<(), IntakeError> {
        if self.ledger.is_some() {
            return Err(IntakeError::DurableState(
                "deployment cannot activate before configuration is committed".to_string(),
            ));
        }
        self.audit.append(&RuntimeAuditEvent {
            deployment_id: self.deployment_id.clone(),
            phase: "runtime".to_string(),
            result: "activated".to_string(),
            reason: None,
            recorded_at: at,
        })
    }
}

impl<'a, A: RuntimeActivationAdapter> DeploymentIntake<'a, A> {
    pub fn new(
        trusted_keys: &'a BTreeMap<String, VerifyingKey>,
        policy: &'a RuntimeEnvelopePolicy,
        runtime_paused: bool,
        ledger: RuntimeNonceLedger,
        audit: RuntimeAuditLog,
        adapter: &'a mut A,
    ) -> Self {
        Self {
            trusted_keys,
            policy,
            runtime_paused,
            ledger,
            audit,
            adapter,
        }
    }

    pub fn prepare(
        mut self,
        signed: &SignedDeploymentEnvelope,
        now: DateTime<Utc>,
    ) -> Result<(ActivationRequest, DeploymentReservation), IntakeError> {
        let verified = match verify_envelope(signed, self.trusted_keys, self.policy, now, |nonce| {
            self.ledger.contains(nonce)
        }) {
            Ok(verified) => verified,
            Err(error) => {
                append_rejection(
                    &mut self.audit,
                    &signed.envelope.deployment_id,
                    now,
                    &error.to_string(),
                )?;
                return Err(error.into());
            }
        };
        let mut request = match activation_request(&verified, self.runtime_paused) {
            Ok(request) => request,
            Err(error) => {
                append_rejection(
                    &mut self.audit,
                    &signed.envelope.deployment_id,
                    now,
                    &error.to_string(),
                )?;
                return Err(error);
            }
        };
        self.audit.append(&RuntimeAuditEvent {
            deployment_id: request.deployment_id.clone(),
            phase: "pre_activation".to_string(),
            result: "verified".to_string(),
            reason: None,
            recorded_at: now,
        })?;
        if let Err(error) = self.adapter.activate_at(&mut request, now) {
            self.audit.append(&RuntimeAuditEvent {
                deployment_id: request.deployment_id.clone(),
                phase: "configuration".to_string(),
                result: "failed".to_string(),
                reason: Some(error.clone()),
                recorded_at: now,
            })?;
            return Err(IntakeError::Activation(error));
        }
        let reservation = DeploymentReservation {
            nonce: signed.envelope.nonce.clone(),
            deployment_id: signed.envelope.deployment_id.clone(),
            ledger: Some(self.ledger),
            audit: self.audit,
        };
        Ok((request, reservation))
    }
}

fn activation_request(
    verified: &VerifiedDeploymentEnvelope,
    runtime_paused: bool,
) -> Result<ActivationRequest, IntakeError> {
    if runtime_paused {
        return Err(IntakeError::RuntimePaused);
    }
    let modes = verified
        .0
        .allowed_intent_types
        .iter()
        .filter_map(|intent| match intent {
            AllowedIntentType::StartPaper => Some(ActivationMode::Paper),
            AllowedIntentType::StartShadow => Some(ActivationMode::Shadow),
            AllowedIntentType::StartLiveSmall => Some(ActivationMode::LiveSmall),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [mode] = modes.as_slice() else {
        return Err(IntakeError::InvalidActivationIntent);
    };
    let artifacts = verified
        .0
        .allowed_intent_types
        .iter()
        .filter_map(|intent| match intent {
            AllowedIntentType::LoadFactor => Some(ActivationArtifact::Formula),
            AllowedIntentType::LoadModel => Some(ActivationArtifact::FrozenModel),
            AllowedIntentType::LoadProbabilityReversal => {
                Some(ActivationArtifact::ProbabilityReversal)
            }
            AllowedIntentType::LoadAllocatorPolicy => Some(ActivationArtifact::XsPolicy),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [artifact] = artifacts.as_slice() else {
        return Err(IntakeError::InvalidArtifactIntent);
    };
    if verified.0.instruments.iter().collect::<BTreeSet<_>>().len() != verified.0.instruments.len()
    {
        return Err(IntakeError::DuplicateInstrument);
    }
    let approved = match mode {
        ActivationMode::Paper => verified.0.approval_class == ApprovalClass::Paper,
        ActivationMode::Shadow => verified.0.approval_class == ApprovalClass::Shadow,
        ActivationMode::LiveSmall => {
            verified.0.approval_class == ApprovalClass::HumanApprovedLiveSmall
        }
    };
    if !approved {
        return Err(IntakeError::ApprovalClassMismatch);
    }
    Ok(ActivationRequest {
        deployment_id: verified.0.deployment_id.clone(),
        asset_revision_id: verified.0.asset_revision_id.clone(),
        promotion_id: verified.0.promotion_id.clone(),
        bundle_id: verified.0.bundle_id.clone(),
        bundle_hash: verified.0.bundle_hash.clone(),
        account_id: verified.0.account_id.clone(),
        venue: verified.0.venue.clone(),
        market: None,
        cex_execution_costs: None,
        instruments: verified.0.instruments.clone(),
        artifact: *artifact,
        mode: *mode,
        max_notional: verified.0.max_notional,
        max_symbol_exposure: verified.0.max_symbol_exposure,
        max_order_size: verified.0.max_order_size,
        max_slippage_bps: verified.0.max_slippage_bps,
    })
}

fn append_rejection(
    audit: &mut RuntimeAuditLog,
    deployment_id: &str,
    now: DateTime<Utc>,
    reason: &str,
) -> Result<(), IntakeError> {
    audit.append(&RuntimeAuditEvent {
        deployment_id: deployment_id.to_string(),
        phase: "verification".to_string(),
        result: "rejected".to_string(),
        reason: Some(reason.to_string()),
        recorded_at: now,
    })
}

fn ensure_parent(path: &Path) -> Result<(), IntakeError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(durable_error)?;
    }
    Ok(())
}

fn durable_error(error: std::io::Error) -> IntakeError {
    IntakeError::DurableState(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use governance::DeploymentEnvelope;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "deployment envelope test fixture constructs relative validity window"
    )]
    fn same_class_auto_live_small_is_not_runtime_authority() {
        let now = Utc::now();
        let verified = VerifiedDeploymentEnvelope(DeploymentEnvelope {
            deployment_id: "deployment-auto-live".to_string(),
            asset_revision_id: "candidate-1".to_string(),
            promotion_id: "promotion-1".to_string(),
            promotion_manifest_hash: "a".repeat(64),
            bundle_id: "bundle-1".to_string(),
            bundle_hash: "b".repeat(64),
            runtime_config_hash: "c".repeat(64),
            risk_policy_hash: "d".repeat(64),
            account_id: "account-1".to_string(),
            venue: "binance".to_string(),
            instruments: vec!["BTCUSDT".to_string()],
            allowed_intent_types: vec![
                AllowedIntentType::LoadFactor,
                AllowedIntentType::StartLiveSmall,
            ],
            max_notional: 100.0,
            max_symbol_exposure: 50.0,
            max_order_size: 10.0,
            max_slippage_bps: 2.0,
            valid_from: now - Duration::minutes(1),
            expires_at: now + Duration::minutes(10),
            nonce: "nonce-auto-live".to_string(),
            approval_class: ApprovalClass::SameClassAutoLiveSmall,
            approval_signatures: vec!["approval-1".to_string()],
            payload_hash: "e".repeat(64),
        });

        assert!(matches!(
            activation_request(&verified, false),
            Err(IntakeError::ApprovalClassMismatch)
        ));
    }

    #[test]
    fn cross_spread_and_nonzero_funding_are_rejected_for_cex_execution() {
        let mut costs = RuntimeCosts {
            fee_bps: 2.0,
            rebate_bps: 0.0,
            funding_bps: 0.0,
            latency_bps: 0.5,
            slippage_bps: 0.0,
            cross_spread: false,
            position_notional_usd: 0.0,
            capacity_depth_levels: 0,
            max_book_depth_fraction: 0.0,
        };
        assert!(require_supported_cex_execution(&costs).is_ok());
        costs.cross_spread = true;
        assert!(require_supported_cex_execution(&costs)
            .unwrap_err()
            .contains("does not support cross-spread execution"));
        costs.cross_spread = false;
        costs.funding_bps = 0.1;
        assert!(require_supported_cex_execution(&costs)
            .unwrap_err()
            .contains("does not support non-zero funding costs"));
    }

    #[test]
    fn sealed_capacity_caps_runtime_notional() {
        let mut costs = RuntimeCosts {
            fee_bps: 0.0,
            rebate_bps: 0.0,
            funding_bps: 0.0,
            latency_bps: 0.0,
            slippage_bps: 0.0,
            cross_spread: false,
            position_notional_usd: 0.0,
            capacity_depth_levels: 0,
            max_book_depth_fraction: 0.0,
        };
        let requested = rust_decimal::Decimal::from(500);
        assert_eq!(
            bound_notional_by_sealed_capacity(requested, &costs).unwrap(),
            requested
        );
        costs.position_notional_usd = 100.0;
        costs.capacity_depth_levels = 5;
        costs.max_book_depth_fraction = 0.1;
        assert_eq!(
            bound_notional_by_sealed_capacity(requested, &costs).unwrap(),
            rust_decimal::Decimal::from(100)
        );
    }
}
