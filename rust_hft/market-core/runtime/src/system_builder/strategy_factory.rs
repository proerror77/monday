#[allow(unused_imports)]
use super::{RuntimeStrategyConfig, StrategyParams, StrategyType, SystemBuilder};
use hft_core::{HftError, HftResult};
use ports::Strategy as StrategyTrait;
use std::collections::HashSet;
use tracing::{info, warn};

#[derive(Debug, thiserror::Error)]
pub enum StrategyFactoryError {
    #[error("策略功能未啟用: {0}")]
    FeatureDisabled(&'static str),
    #[error("策略參數缺失: {0}")]
    InvalidParams(String),
    #[error("策略建立失敗: {0}")]
    BuildFailure(String),
}

impl From<StrategyFactoryError> for HftError {
    fn from(err: StrategyFactoryError) -> Self {
        HftError::Config(err.to_string())
    }
}

pub(super) fn create_strategy_instances_from_config_with_risk(
    config: &RuntimeStrategyConfig,
    risk_config: Option<&super::RiskConfig>,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    match config.strategy_type {
        StrategyType::Formula | StrategyType::FrozenModel => create_formula_strategies(config),
        StrategyType::ProbabilityReversal => create_probability_reversal(config),
        StrategyType::GbdtWick => create_gbdt_wick_strategy(config, risk_config),
        StrategyType::XsPolicy => create_xs_policy_strategy(config, risk_config),
    }
}

fn create_xs_policy_strategy(
    config: &RuntimeStrategyConfig,
    risk_config: Option<&super::RiskConfig>,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    let StrategyParams::XsPolicy {
        policy,
        precisions,
        initial_equity_usd,
        target_venue,
        cross_spread,
        max_symbol_exposure,
        max_order_notional,
        max_portfolio_notional,
        max_order_quantity,
        max_position_quantity,
    } = &config.params
    else {
        return Err(
            StrategyFactoryError::InvalidParams("XsPolicy parameters required".into()).into(),
        );
    };
    let mut portfolio_cap = max_portfolio_notional.filter(|d| *d > rust_decimal::Decimal::ZERO);
    let passive_pending_cap = (!*cross_spread)
        .then(|| {
            risk_config.and_then(|r| {
                r.enhanced
                    .as_ref()
                    .and_then(|e| e.max_pending_order_notional)
                    .or(r.max_pending_order_notional)
            })
        })
        .flatten();
    for cand in [
        Some(config.risk_limits.max_notional),
        risk_config.map(|r| r.global_notional_limit),
        risk_config
            .and_then(|r| r.strategy_overrides.get(&config.name))
            .and_then(|o| o.max_notional),
        passive_pending_cap,
    ]
    .into_iter()
    .flatten()
    .filter(|d| *d > rust_decimal::Decimal::ZERO)
    {
        portfolio_cap = Some(portfolio_cap.map_or(cand, |cur| cur.min(cand)));
    }

    // Mirror RiskManagerFactory::create_strategy_aware_risk_manager for cumulative position caps.
    let projected_pos_cap = risk_config.map(|r| {
        r.enhanced
            .as_ref()
            .map(|e| e.max_position_per_symbol)
            .filter(|d| *d > rust_decimal::Decimal::ZERO)
            .unwrap_or(r.global_position_limit)
    });
    let override_pos_cap = risk_config
        .and_then(|r| r.strategy_overrides.get(&config.name))
        .and_then(|o| o.max_position);
    let fallback_limits_pos = risk_config
        .is_none()
        .then_some(config.risk_limits.max_position);
    let mut position_qty_cap = max_position_quantity.filter(|d| *d > rust_decimal::Decimal::ZERO);
    for cand in [projected_pos_cap, override_pos_cap, fallback_limits_pos]
        .into_iter()
        .flatten()
        .filter(|d| *d > rust_decimal::Decimal::ZERO)
    {
        position_qty_cap = Some(position_qty_cap.map_or(cand, |cur| cur.min(cand)));
    }

    let mut effective_order_notional = *max_order_notional;
    if let Some(enh_ord) = risk_config
        .and_then(|r| r.enhanced.as_ref())
        .map(|e| e.max_order_notional)
        .filter(|d| *d > rust_decimal::Decimal::ZERO)
    {
        effective_order_notional = effective_order_notional.min(enh_ord);
    }

    let strategy = super::xs_policy_strategy::XsPolicyShadowStrategy::new(
        super::xs_policy_strategy::XsPolicyStrategyInit {
            name: config.name.clone(),
            policy: (**policy).clone(),
            precisions: precisions.clone(),
            initial_equity_usd: *initial_equity_usd,
            target_venue: *target_venue,
            cross_spread: *cross_spread,
            max_symbol_exposure: *max_symbol_exposure,
            max_order_notional: effective_order_notional,
            max_portfolio_notional: portfolio_cap,
            max_order_quantity: *max_order_quantity,
            max_position_quantity: position_qty_cap,
        },
    )?;
    Ok(vec![Box::new(strategy)])
}

#[cfg(feature = "strategy-gbdt-wick")]
fn effective_gbdt_symbol_cooldown_ms(
    risk_config: Option<&super::RiskConfig>,
    strategy_config: &RuntimeStrategyConfig,
) -> i64 {
    // DefaultRiskManager in risk_manager_factory.rs defaults to 100ms per-symbol cooldown when
    // `enhanced` is absent, so always enforce at least 100ms as the base floor.
    let mut cooldown_ms = 100_u64.max(strategy_config.risk_limits.cooldown_ms);
    if let Some(risk) = risk_config {
        if let Some(enhanced) = risk.enhanced.as_ref() {
            cooldown_ms = cooldown_ms.max(enhanced.symbol_order_cooldown_ms);
        }
        if let Some(override_cfg) = risk.strategy_overrides.get(&strategy_config.name) {
            if let Some(override_ms) = override_cfg.order_cooldown_ms {
                cooldown_ms = cooldown_ms.max(override_ms);
            }
        }
    }
    i64::try_from(cooldown_ms)
        .unwrap_or(1_000)
        .saturating_add(50)
}

fn create_gbdt_wick_strategy(
    config: &RuntimeStrategyConfig,
    risk_config: Option<&super::RiskConfig>,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    #[cfg(feature = "strategy-gbdt-wick")]
    {
        let StrategyParams::GbdtWick {
            ensemble,
            precisions,
            initial_equity_usd,
            target_venue,
            clock_interval_micros,
            state_path,
            init_timestamp_ms,
            micro_toxicity,
            regime_sizing,
            dual_depth_routing,
        } = &config.params
        else {
            return Err(
                StrategyFactoryError::InvalidParams("GbdtWick parameters required".into()).into(),
            );
        };
        let mapped_precisions: Vec<strategy_gbdt_wick::config::SymbolPrecision> = precisions
            .iter()
            .map(|p| strategy_gbdt_wick::config::SymbolPrecision {
                symbol: p.symbol.clone(),
                tick_size: p.tick_size,
                qty_step: p.qty_step,
                min_order_qty: p.min_order_qty,
                min_notional_value: p.min_notional_value,
            })
            .collect();
        let mut core_config = if *target_venue == hft_core::VenueId::BINANCE_FUTURES {
            strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_binance_usdm(
                mapped_precisions,
                *initial_equity_usd,
            )
        } else {
            strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(
                mapped_precisions,
                *initial_equity_usd,
            )
        };
        if !config.symbols.is_empty() {
            core_config.symbols = config
                .symbols
                .iter()
                .map(|s| s.as_str().to_string())
                .collect();
        }
        core_config.regime_sizing =
            regime_sizing.map(|cfg| strategy_gbdt_wick::config::RegimeSizingPolicy {
                isolated_mult: cfg.isolated_mult,
                partial_sync_mult: cfg.partial_sync_mult,
                broad_sync_mult: cfg.broad_sync_mult,
            });
        core_config.dual_depth_routing =
            dual_depth_routing.map(|cfg| strategy_gbdt_wick::config::DualDepthRoutingPolicy {
                secondary_depth_bps: cfg.secondary_depth_bps,
                allow_secondary_in_isolated: cfg.allow_secondary_in_isolated,
                allow_secondary_in_partial_sync: cfg.allow_secondary_in_partial_sync,
                allow_secondary_in_broad_sync: cfg.allow_secondary_in_broad_sync,
            });
        let effective_init_timestamp_ms = if *init_timestamp_ms == 0 {
            (hft_core::now_micros() / 1_000) as i64
        } else {
            *init_timestamp_ms
        };
        let has_dual_depth = core_config.dual_depth_routing.is_some();
        let mut strategy =
            strategy_gbdt_wick::GbdtWickStrategy::new(strategy_gbdt_wick::GbdtWickStrategyConfig {
                name: config.name.clone(),
                core_config,
                ensemble: (**ensemble).clone(),
                target_venue: *target_venue,
                clock_interval_micros: clock_interval_micros
                    .unwrap_or(strategy_gbdt_wick::strategy::DEFAULT_CLOCK_INTERVAL_MICROS),
                state_path: state_path.as_ref().map(std::path::PathBuf::from),
                init_timestamp_ms: effective_init_timestamp_ms,
                micro_toxicity: micro_toxicity.as_ref().map(|cfg| {
                    strategy_gbdt_wick::MicroToxicityStrategyConfig {
                        guard_config: cfg.guard,
                        model: cfg.model.clone(),
                    }
                }),
            })
            .map_err(|error| StrategyFactoryError::BuildFailure(error.to_string()))?;
        if has_dual_depth {
            let stagger_ms = effective_gbdt_symbol_cooldown_ms(risk_config, config);
            strategy.set_entry_cooldown_stagger_ms(stagger_ms);
        }
        Ok(vec![Box::new(strategy)])
    }
    #[cfg(not(feature = "strategy-gbdt-wick"))]
    {
        let _ = (config, risk_config);
        Err(StrategyFactoryError::FeatureDisabled("strategy-gbdt-wick").into())
    }
}

fn create_probability_reversal(
    config: &RuntimeStrategyConfig,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    #[cfg(feature = "strategy-probability-reversal")]
    {
        let StrategyParams::ProbabilityReversal {
            spec,
            max_order_notional,
            max_order_quantity,
        } = &config.params
        else {
            return Err(StrategyFactoryError::InvalidParams(
                "ProbabilityReversal parameters required".into(),
            )
            .into());
        };
        let expected = spec
            .episodes
            .iter()
            .flat_map(|e| [e.up_token.clone(), e.down_token.clone()])
            .collect::<std::collections::BTreeSet<_>>();
        let actual = config
            .symbols
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        if expected != actual || actual.len() != config.symbols.len() {
            return Err(StrategyFactoryError::InvalidParams(
                "episode outcome tokens differ from configured instruments".into(),
            )
            .into());
        }
        let strategy = strategy_probability_reversal::ProbabilityReversalStrategy::new(
            strategy_probability_reversal::ProbabilityStrategyConfig {
                name: config.name.clone(),
                spec: (**spec).clone(),
                max_order_notional: *max_order_notional,
                max_order_quantity: *max_order_quantity,
            },
        )
        .map_err(|error| StrategyFactoryError::BuildFailure(error.to_string()))?;
        Ok(vec![Box::new(strategy)])
    }
    #[cfg(not(feature = "strategy-probability-reversal"))]
    {
        let _ = config;
        Err(StrategyFactoryError::FeatureDisabled("strategy-probability-reversal").into())
    }
}

impl SystemBuilder {
    pub(super) fn register_strategy_from_config(
        mut self,
        strategy_config: &RuntimeStrategyConfig,
    ) -> Self {
        match create_strategy_instances_from_config_with_risk(
            strategy_config,
            Some(&self.config.risk),
        ) {
            Ok(instances) => {
                for strategy in instances {
                    info!("註冊策略實例: {}", strategy.id());
                    self.strategies.push(strategy);
                }
            }
            Err(err) => {
                warn!("無法建立策略 {}: {}", strategy_config.name, err);
            }
        }
        self
    }

    pub(super) fn try_register_strategies_from_config(mut self) -> HftResult<Self> {
        let mut strategy_ids = self
            .strategies
            .iter()
            .map(|strategy| strategy.id().to_string())
            .collect::<HashSet<_>>();
        let configured = self.config.strategies.clone();
        for strategy_config in &configured {
            let instances = create_strategy_instances_from_config_with_risk(
                strategy_config,
                Some(&self.config.risk),
            )?;
            if instances.is_empty() {
                return Err(HftError::Config(format!(
                    "strategy '{}' created no runtime instances",
                    strategy_config.name
                )));
            }
            for strategy in instances {
                let strategy_id = strategy.id().to_string();
                if !strategy_ids.insert(strategy_id.clone()) {
                    return Err(HftError::Config(format!(
                        "duplicate strategy instance id: {strategy_id}"
                    )));
                }
                info!("strictly registered strategy instance: {strategy_id}");
                self.strategies.push(strategy);
            }
        }
        Ok(self)
    }
}

fn create_formula_strategies(
    _config: &RuntimeStrategyConfig,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    #[cfg(feature = "strategy-formula")]
    {
        let (
            program,
            max_order_notional,
            signal_threshold,
            target_position,
            evaluation_interval_millis,
            execution_contract,
        ) = match (&_config.strategy_type, &_config.params) {
            (
                StrategyType::Formula,
                StrategyParams::Formula {
                    ast,
                    max_order_notional,
                    signal_threshold,
                    target_position,
                    evaluation_interval_millis,
                    execution_contract,
                },
            ) => (
                strategy_formula::FormulaProgram::Formula(ast.clone()),
                *max_order_notional,
                *signal_threshold,
                *target_position,
                *evaluation_interval_millis,
                execution_contract.as_ref(),
            ),
            (
                StrategyType::FrozenModel,
                StrategyParams::FrozenModel {
                    program,
                    max_order_notional,
                    execution_contract,
                },
            ) => (
                strategy_formula::FormulaProgram::FrozenModel(program.clone()),
                *max_order_notional,
                0.0,
                true,
                Some(program.observation_frequency_millis),
                Some(execution_contract),
            ),
            _ => {
                return Err(StrategyFactoryError::InvalidParams(format!(
                    "Factor strategy kind and parameters differ: {}",
                    _config.name
                ))
                .into())
            }
        };
        _config
            .symbols
            .iter()
            .map(|symbol| {
                let instance_id = format!("{}:{}", _config.name, symbol.as_str());
                strategy_formula::FormulaStrategy::new(strategy_formula::FormulaStrategyConfig {
                    name: instance_id,
                    symbol: symbol.clone(),
                    program: program.clone(),
                    max_order_notional,
                    signal_threshold,
                    target_position,
                    evaluation_interval_millis,
                    target_venue: execution_contract.as_ref().map(|contract| contract.venue),
                    venue_spec: execution_contract
                        .as_ref()
                        .map(|contract| contract.venue_spec.clone()),
                    cross_spread: execution_contract
                        .as_ref()
                        .map(|contract| contract.cross_spread),
                })
                .map(|strategy| Box::new(strategy) as Box<dyn StrategyTrait>)
                .map_err(|error| StrategyFactoryError::BuildFailure(error.to_string()).into())
            })
            .collect()
    }
    #[cfg(not(feature = "strategy-formula"))]
    {
        Err(StrategyFactoryError::FeatureDisabled("strategy-formula").into())
    }
}
