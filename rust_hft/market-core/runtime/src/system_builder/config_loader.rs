mod catalog;

use catalog::{convert_venue_config, load_instrument_catalog, load_venue_catalog};
use std::collections::HashMap;
use std::fs;

use serde::Deserialize;
use serde_yaml::Value as YamlValue;
use thiserror::Error;
use tracing::warn;

use engine::dataflow::FlipPolicy;
use hft_core::{Symbol, VenueId};
use rust_decimal::Decimal;
use shared_config as shared;
use shared_config::SystemConfig as SharedSystemConfig;
use shared_instrument::InstrumentCatalog;

use super::{
    CpuAffinityConfig, ExecutionQueueSettings, InfraConfig, PortfolioSpec, RuntimeStrategyConfig,
    StrategyParams, StrategyRiskLimits, SystemConfig, SystemEngineConfig, VenueConfig, VenueType,
};

#[derive(Debug, Error)]
enum LoaderError {
    #[error("配置驗證失敗: {0:?}")]
    Validation(Vec<String>),
    #[error("failed to read instrument catalog {path:?}: {source}")]
    ReadCatalog {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse instrument catalog {path:?}: {source}")]
    ParseCatalog {
        path: std::path::PathBuf,
        source: serde_yaml::Error,
    },
}

struct ValidationContext {
    strict: bool,
    warnings: Vec<String>,
}

impl ValidationContext {
    fn new(strict: bool) -> Self {
        Self {
            strict,
            warnings: Vec::new(),
        }
    }

    fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        warn!("{}", message);
        self.warnings.push(message);
    }

    fn finalize(self) -> Result<(), LoaderError> {
        if self.strict && !self.warnings.is_empty() {
            Err(LoaderError::Validation(self.warnings))
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeV2Overlay {
    #[serde(default)]
    quotes_only: bool,
    #[serde(default)]
    engine: RuntimeEngineOverlay,
    #[serde(default)]
    venues: Vec<RuntimeVenueOverlay>,
    #[serde(default)]
    router: Option<ports::RouterConfig>,
    #[serde(default)]
    infra: Option<InfraConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeEngineOverlay {
    #[serde(default)]
    intent_max_latency_us: Option<u64>,
    #[serde(default)]
    intent_max_slippage_bps: Option<i32>,
    #[serde(default)]
    intent_max_order_notional: Option<Decimal>,
    #[serde(default)]
    intent_max_order_quantity: Option<Decimal>,
    #[serde(default)]
    flip_policy: Option<FlipPolicy>,
    #[serde(default)]
    cpu_affinity: Option<CpuAffinityConfig>,
    #[serde(default)]
    execution_queue: Option<ExecutionQueueSettings>,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeVenueOverlay {
    #[serde(default)]
    ws_public: Option<String>,
    #[serde(default)]
    ws_private: Option<String>,
    #[serde(default)]
    rest: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    passphrase: Option<String>,
    #[serde(default)]
    secret_ref_api_key: Option<String>,
    #[serde(default)]
    secret_ref_secret: Option<String>,
    #[serde(default)]
    secret_ref_passphrase: Option<String>,
    #[serde(default)]
    capabilities: RuntimeVenueCapabilitiesOverlay,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeVenueCapabilitiesOverlay {
    #[serde(default)]
    ws_order_placement: Option<bool>,
    #[serde(default)]
    snapshot_crc: Option<bool>,
    #[serde(default)]
    all_in_one_topics: Option<bool>,
    #[serde(default)]
    private_ws_heartbeat: Option<bool>,
    #[serde(default)]
    use_incremental_books: Option<bool>,
}

impl SystemConfig {
    /// Preserve the explicitly configured catalog used for v2 symbol resolution.
    pub fn from_yaml_with_catalog(
        path: &str,
    ) -> Result<(Self, Option<InstrumentCatalog>), Box<dyn std::error::Error>> {
        parse_config(&fs::read_to_string(path)?)
    }
}

#[cfg(test)]
pub(crate) fn load_config_from_str(
    content: &str,
) -> Result<SystemConfig, Box<dyn std::error::Error>> {
    parse_config(content).map(|(config, _)| config)
}

fn parse_config(
    content: &str,
) -> Result<(SystemConfig, Option<InstrumentCatalog>), Box<dyn std::error::Error>> {
    let expanded_content = expand_env_vars(content)?;
    let root: YamlValue = serde_yaml::from_str(&expanded_content)?;
    match root.get("schema_version").and_then(YamlValue::as_str) {
        Some("v2") => {}
        Some(other) => {
            return Err(Box::new(LoaderError::Validation(vec![format!(
                "unsupported runtime config schema_version '{other}'; expected 'v2'"
            )])));
        }
        None => {
            return Err(Box::new(LoaderError::Validation(vec![
                "runtime config requires explicit schema_version: v2".to_string(),
            ])));
        }
    }

    let shared_cfg = shared::SystemConfig::from_yaml_str(&expanded_content)?;
    reject_unsupported_shared_venue_ids(&shared_cfg)?;
    let overlay: RuntimeV2Overlay = serde_yaml::from_str(&expanded_content)?;

    let catalog_path = std::env::var_os("HFT_INSTRUMENT_CATALOG");
    let catalog = load_instrument_catalog(catalog_path.as_deref())?;
    let (mut cfg, validation) = convert_shared_config(shared_cfg, overlay, catalog.as_ref())
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    normalize_execution_modes(&mut cfg);
    validate_runtime_config(&cfg)
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    validation
        .finalize()
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    // The implicit default file remains a source of symbol and venue defaults only.
    Ok((cfg, catalog.filter(|_| catalog_path.is_some())))
}

fn reject_unsupported_shared_venue_ids(shared_cfg: &SharedSystemConfig) -> Result<(), LoaderError> {
    let errors = shared_cfg
        .venues
        .iter()
        .filter(|venue| venue.venue_type == VenueId::BINANCE_FUTURES)
        .map(|venue| {
            format!(
                "venue '{}' uses BINANCE_FUTURES directly in schema v2; configure venue_type: Binance with execution_config.market: usdm",
                venue.name
            )
        })
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(LoaderError::Validation(errors))
    }
}

fn normalize_execution_modes(config: &mut SystemConfig) {
    for venue in &mut config.venues {
        let Some(mode) = venue.execution_mode.as_mut() else {
            continue;
        };
        if mode.eq_ignore_ascii_case("paper") {
            *mode = "Paper".to_string();
        } else if mode.eq_ignore_ascii_case("live") {
            *mode = "Live".to_string();
        } else if mode.eq_ignore_ascii_case("testnet") {
            *mode = "Testnet".to_string();
        }
    }
}

fn validate_runtime_config(config: &SystemConfig) -> Result<(), LoaderError> {
    let mut errors = Vec::new();
    if let Err(error) = config.engine.validate_intent_execution_limits() {
        errors.push(error);
    }
    if config.engine.balance_reconcile_tolerance_usd < Decimal::ZERO {
        errors.push("engine.balance_reconcile_tolerance_usd must be non-negative".to_string());
    }
    if config.engine.auto_cancel_exchange_only {
        errors.push(
            "engine.auto_cancel_exchange_only is deprecated and unsupported because only the runtime OMS control plane can safely classify exchange-only orders"
                .to_string(),
        );
    }
    for venue in &config.venues {
        if venue.secret_ref_api_key.is_some()
            || venue.secret_ref_secret.is_some()
            || venue.secret_ref_passphrase.is_some()
        {
            errors.push(format!(
                "venue '{}' uses retired secret_ref_* credential indirection; supply runtime environment variables directly",
                venue.name
            ));
        }
        if matches!(
            &venue.venue_type,
            VenueType::Hyperliquid | VenueType::Lighter | VenueType::Backpack
        ) {
            errors.push(format!(
                "venue '{}' uses retired runtime adapter {:?}",
                venue.name, venue.venue_type
            ));
        }
        if let Some(mode) = venue.execution_mode.as_deref() {
            if !mode.eq_ignore_ascii_case("paper")
                && !mode.eq_ignore_ascii_case("live")
                && !mode.eq_ignore_ascii_case("testnet")
            {
                errors.push(format!(
                    "venue '{}' execution_mode '{}' is invalid; expected Paper, Live, or Testnet",
                    venue.name, mode
                ));
            }
        }
        if venue.venue_type == VenueType::Polymarket
            && venue
                .execution_mode
                .as_deref()
                .is_some_and(|mode| mode.eq_ignore_ascii_case("testnet"))
        {
            errors.push(format!(
                "venue '{}' Polymarket does not support Testnet execution_mode",
                venue.name
            ));
        }
        if venue.venue_type == VenueType::Polymarket
            && venue
                .execution_mode
                .as_deref()
                .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
        {
            if venue.simulate_execution {
                errors.push(format!(
                    "venue '{}' Polymarket Live execution cannot set simulate_execution=true",
                    venue.name
                ));
            }
            let signature_type = venue
                .execution_config
                .as_ref()
                .and_then(|value| value.get("signature_type"))
                .and_then(YamlValue::as_str);
            if !signature_type
                .is_some_and(|value| !value.trim().is_empty() && !value.contains("${"))
            {
                errors.push(format!(
                    "venue '{}' Polymarket Live execution requires an explicit execution_config.signature_type",
                    venue.name
                ));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(LoaderError::Validation(errors))
    }
}

fn convert_shared_config(
    shared_cfg: SharedSystemConfig,
    overlay: RuntimeV2Overlay,
    instrument_catalog: Option<&InstrumentCatalog>,
) -> Result<(SystemConfig, ValidationContext), LoaderError> {
    let engine = SystemEngineConfig {
        queue_capacity: shared_cfg.engine.queue_capacity,
        stale_us: shared_cfg.engine.stale_us,
        intent_max_latency_us: overlay.engine.intent_max_latency_us.unwrap_or(3_000),
        intent_max_slippage_bps: overlay.engine.intent_max_slippage_bps,
        intent_max_order_notional: overlay.engine.intent_max_order_notional,
        intent_max_order_quantity: overlay.engine.intent_max_order_quantity,
        top_n: shared_cfg.engine.top_n,
        flip_policy: overlay.engine.flip_policy.unwrap_or(FlipPolicy::OnUpdate),
        cpu_affinity: overlay.engine.cpu_affinity.unwrap_or_default(),
        ack_timeout_ms: shared_cfg.engine.ack_timeout_ms,
        reconcile_interval_ms: shared_cfg.engine.reconcile_interval_ms,
        balance_reconcile_tolerance_usd: shared_cfg.engine.balance_reconcile_tolerance_usd,
        auto_cancel_exchange_only: shared_cfg.engine.auto_cancel_exchange_only,
        execution_queue: overlay.engine.execution_queue.unwrap_or_default(),
    };

    let strict = is_strict_mode();
    let auto_fill = allow_autofill_symbols();
    let venue_catalog = load_venue_catalog();

    let mut validation = ValidationContext::new(strict);

    let mut venue_overlays = overlay.venues.into_iter();
    let venues: Vec<VenueConfig> = shared_cfg
        .venues
        .into_iter()
        .map(|cfg| {
            let venue_overlay = venue_overlays.next().unwrap_or_default();
            convert_venue_config(
                cfg,
                venue_overlay,
                instrument_catalog,
                venue_catalog.as_ref(),
                auto_fill,
                &mut validation,
            )
        })
        .collect();

    let symbol_whitelist: std::collections::HashSet<Symbol> = venues
        .iter()
        .flat_map(|venue| venue.symbol_catalog.iter().filter_map(|id| id.symbol()))
        .collect();

    let strategies = shared_cfg
        .strategies
        .into_iter()
        .map(|cfg| {
            convert_strategy_config(
                cfg,
                instrument_catalog,
                Some(&symbol_whitelist),
                &mut validation,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let risk = shared_cfg.risk;

    let portfolios = shared_cfg
        .portfolios
        .into_iter()
        .map(|p| PortfolioSpec {
            name: p.name,
            strategies: p.strategies,
            max_notional: p.max_notional,
            max_position: p.max_position,
            max_drawdown_pct: None,
            notes: None,
        })
        .collect();

    Ok((
        SystemConfig {
            engine,
            venues,
            strategies,
            risk,
            quotes_only: overlay.quotes_only,
            router: overlay.router,
            infra: overlay.infra,
            strategy_accounts: shared_cfg.strategy_accounts,
            portfolios,
        },
        validation,
    ))
}

fn convert_strategy_config(
    cfg: shared::StrategyConfig,
    catalog: Option<&InstrumentCatalog>,
    venue_symbols: Option<&std::collections::HashSet<Symbol>>,
    ctx: &mut ValidationContext,
) -> Result<RuntimeStrategyConfig, LoaderError> {
    let name = cfg.name;
    let strategy_type = cfg.strategy_type;
    let symbols = cfg.symbols;
    let params = cfg.params;
    let risk_limits_cfg = cfg.risk_limits;

    if let Some(cat) = catalog {
        for sym in &symbols {
            if !cat.has_symbol(sym) {
                ctx.warn(format!(
                    "策略 {} 參考的商品 {} 未在 instrument catalog 中定義",
                    name,
                    sym.as_str()
                ));
            }
        }
    }

    if let Some(whitelist) = venue_symbols {
        for sym in &symbols {
            if !whitelist.contains(sym) {
                ctx.warn(format!(
                    "策略 {} 使用的商品 {} 未出現在任何 venue 的 symbol_catalog 中",
                    name,
                    sym.as_str()
                ));
            }
        }
    }

    let risk_limits = risk_limits_cfg
        .clone()
        .map(|limits| StrategyRiskLimits {
            max_notional: limits.max_notional.unwrap_or(Decimal::ZERO),
            max_position: limits.max_position.unwrap_or(Decimal::ZERO),
            daily_loss_limit: limits.daily_loss_limit.unwrap_or(Decimal::ZERO),
            cooldown_ms: limits.cooldown_ms.unwrap_or(0),
        })
        .unwrap_or_else(|| StrategyRiskLimits {
            max_notional: Decimal::ZERO,
            max_position: Decimal::ZERO,
            daily_loss_limit: Decimal::ZERO,
            cooldown_ms: 0,
        });

    let params = convert_strategy_params(&strategy_type, params).map_err(|msg| {
        LoaderError::Validation(vec![format!("策略 {} 參數配置錯誤: {}", name, msg)])
    })?;
    Ok(RuntimeStrategyConfig {
        name,
        strategy_type,
        symbols,
        params,
        risk_limits,
    })
}

pub(super) fn convert_strategy_params(
    strategy_type: &shared::StrategyType,
    params: shared::StrategyParams,
) -> Result<StrategyParams, String> {
    match (strategy_type, params) {
        (
            shared::StrategyType::Formula,
            shared::StrategyParams::Formula {
                ast,
                max_order_notional,
                signal_threshold,
            },
        ) => Ok(StrategyParams::Formula {
            ast,
            max_order_notional,
            signal_threshold,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: None,
        }),
        (_, _) => Err(format!(
            "strategy_type {:?} 與提供的參數不匹配",
            strategy_type
        )),
    }
}

/// Returns true for retired `${secret:...}` / `${secret_ref:...}` placeholders so they remain
/// unexpanded and fail downstream validation instead of expanding from process env.
fn is_credential_reference(var_name: &str) -> bool {
    var_name.starts_with("secret:") || var_name.starts_with("secret_ref:")
}

fn expand_env_vars(content: &str) -> Result<String, Box<dyn std::error::Error>> {
    let re = regex::Regex::new(r"\$\{([^}]+)\}")?;
    let mut result = content.to_string();
    let mut replacements = HashMap::new();

    for cap in re.captures_iter(content) {
        let full_match = &cap[0];
        let var_name = &cap[1];
        if replacements.contains_key(full_match) {
            continue;
        }

        // Leave retired `${secret:...}` / `${secret_ref:...}` placeholders unexpanded so
        // downstream validation rejects them fail-closed.
        if is_credential_reference(var_name) {
            warn!(
                "leaving retired credential reference unexpanded: {}",
                var_name
            );
            replacements.insert(full_match.to_string(), full_match.to_string());
            continue;
        }

        match std::env::var(var_name) {
            Ok(value) => {
                replacements.insert(full_match.to_string(), value);
            }
            Err(_) => {
                warn!("環境變量 {} 未設置，保留原始格式", var_name);
                replacements.insert(full_match.to_string(), full_match.to_string());
            }
        }
    }

    for (pattern, value) in replacements {
        result = result.replace(&pattern, &value);
    }

    Ok(result)
}

fn is_strict_mode() -> bool {
    match std::env::var("HFT_CONFIG_STRICT") {
        Ok(val) => matches!(val.as_str(), "1" | "true" | "TRUE"),
        Err(_) => false,
    }
}

fn allow_autofill_symbols() -> bool {
    match std::env::var("HFT_AUTOFILL_SYMBOLS") {
        Ok(val) => matches!(val.as_str(), "1" | "true" | "TRUE"),
        Err(_) => false,
    }
}

#[cfg(test)]
#[path = "config_loader_tests.rs"]
mod tests;
