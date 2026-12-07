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

pub fn create_strategy_instances_from_config(
    config: &RuntimeStrategyConfig,
) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
    match config.strategy_type {
        StrategyType::Formula | StrategyType::FrozenModel => create_formula_strategies(config),
        StrategyType::ProbabilityReversal => create_probability_reversal(config),
    }
}

fn create_probability_reversal(config: &RuntimeStrategyConfig) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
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
        match create_strategy_instances_from_config(strategy_config) {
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
            let instances = create_strategy_instances_from_config(strategy_config)?;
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

fn create_formula_strategies(_config: &RuntimeStrategyConfig) -> HftResult<Vec<Box<dyn StrategyTrait>>> {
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
