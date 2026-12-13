use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use serde_yaml::Value as YamlValue;
use thiserror::Error;
use tracing::{info, warn};

use engine::dataflow::FlipPolicy;
use hft_core::{Symbol, VenueId};
use rust_decimal::Decimal;
use shared_config as shared;
use shared_config::SystemConfig as SharedSystemConfig;
use shared_instrument::{InstrumentCatalog, InstrumentCatalogConfig, VenueMeta};

use super::{
    CpuAffinityConfig, ExecutionQueueSettings, InfraConfig, PortfolioSpec, RuntimeStrategyConfig,
    StrategyParams, StrategyRiskLimits, SystemConfig, SystemEngineConfig, VenueCapabilities,
    VenueConfig, VenueType,
};

#[derive(Debug, Error)]
enum LoaderError {
    #[error("配置驗證失敗: {0:?}")]
    Validation(Vec<String>),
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

pub(crate) fn load_config_from_yaml(
    path: &str,
) -> Result<SystemConfig, Box<dyn std::error::Error>> {
    let yaml_content = fs::read_to_string(path)?;
    load_config_from_str(&yaml_content)
}

pub(crate) fn load_config_from_str(
    content: &str,
) -> Result<SystemConfig, Box<dyn std::error::Error>> {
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

    let (mut cfg, validation) = convert_shared_config(shared_cfg, overlay)
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    normalize_execution_modes(&mut cfg);
    validate_runtime_config(&cfg)
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    validation
        .finalize()
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    Ok(cfg)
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
    let instrument_catalog = load_instrument_catalog();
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
                instrument_catalog.as_ref(),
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
                instrument_catalog.as_ref(),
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

fn convert_venue_config(
    cfg: shared::VenueConfig,
    venue_overlay: RuntimeVenueOverlay,
    instrument_catalog: Option<&InstrumentCatalog>,
    venue_catalog: Option<&HashMap<VenueId, VenueMeta>>,
    auto_fill: bool,
    ctx: &mut ValidationContext,
) -> VenueConfig {
    let shared::VenueConfig {
        name,
        account_id,
        venue_type,
        mut symbol_catalog,
        capabilities: cfg_caps,
        inst_type,
        simulate_execution,
        execution_mode,
        data_config,
        execution_config,
    } = cfg;

    let mut venue_meta: Option<VenueMeta> = None;
    if let Some(cat) = instrument_catalog {
        match cat.venue(&venue_type) {
            Ok(meta) => venue_meta = Some(meta.clone()),
            Err(_) => ctx.warn(format!(
                "venue {:?} 未在 instrument catalog 中記錄，將沿用配置預設",
                venue_type
            )),
        }
    }

    if venue_meta.is_none() {
        if let Some(map) = venue_catalog {
            if let Some(meta) = map.get(&venue_type) {
                venue_meta = Some(meta.clone());
            } else {
                ctx.warn(format!(
                    "venue {:?} 未在 venue catalog 中記錄，維持基本配置",
                    venue_type
                ));
            }
        }
    }

    if symbol_catalog.is_empty() {
        if auto_fill {
            if let Some(cat) = instrument_catalog {
                let fallback = cat.instrument_ids_for_venue(&venue_type);
                if fallback.is_empty() {
                    ctx.warn(format!(
                        "symbol_catalog 缺失且 Instrument catalog 中沒有 {:?} 的商品，請補充",
                        venue_type
                    ));
                } else {
                    info!(
                        "symbol_catalog 未設定，從 Instrument catalog 為 {:?} 自動載入 {} 個商品",
                        venue_type,
                        fallback.len()
                    );
                    symbol_catalog = fallback;
                }
            } else {
                ctx.warn(format!(
                    "symbol_catalog 未設定，且缺少 Instrument catalog 以供推導: {:?}",
                    venue_type
                ));
            }
        } else {
            ctx.warn(format!(
                "symbol_catalog 未設定，且未啟用自動補齊 (HFT_AUTOFILL_SYMBOLS=1) - venue {:?}",
                venue_type
            ));
        }
    }

    if let Some(cat) = instrument_catalog {
        for instrument_id in &symbol_catalog {
            if cat.instrument(instrument_id).is_err() {
                ctx.warn(format!(
                    "instrument {} 未在 instrument catalog 中定義",
                    instrument_id.0
                ));
            }
        }
    }

    let capabilities = venue_meta
        .as_ref()
        .map(|meta| &meta.capabilities)
        .cloned()
        .unwrap_or_default();

    let combined_caps = VenueCapabilities {
        supports_incremental_book: cfg_caps.supports_incremental_book
            || capabilities.supports_incremental_book,
        supports_private_ws: cfg_caps.supports_private_ws || capabilities.supports_private_ws,
        allows_post_only: cfg_caps.allows_post_only || capabilities.allows_post_only,
        max_subscriptions: cfg_caps
            .max_subscriptions
            .or(capabilities.max_subscriptions),
        ws_order_placement: venue_overlay
            .capabilities
            .ws_order_placement
            .unwrap_or(cfg_caps.supports_private_ws || capabilities.supports_private_ws),
        snapshot_crc: venue_overlay
            .capabilities
            .snapshot_crc
            .unwrap_or(cfg_caps.snapshot_crc || capabilities.snapshot_crc),
        all_in_one_topics: venue_overlay.capabilities.all_in_one_topics.unwrap_or(
            cfg_caps.supports_incremental_book || capabilities.supports_incremental_book,
        ),
        private_ws_heartbeat: venue_overlay
            .capabilities
            .private_ws_heartbeat
            .unwrap_or(cfg_caps.private_ws_heartbeat || capabilities.private_ws_heartbeat),
        use_incremental_books: venue_overlay.capabilities.use_incremental_books.unwrap_or(
            cfg_caps.supports_incremental_book || capabilities.supports_incremental_book,
        ),
        dynamic_subscriptions: cfg_caps.dynamic_subscriptions || capabilities.dynamic_subscriptions,
    };

    VenueConfig {
        name,
        account_id,
        venue_type: map_venue_type(venue_type),
        ws_public: venue_overlay.ws_public.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.ws_public_endpoint.clone())
        }),
        ws_private: venue_overlay.ws_private.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.ws_private_endpoint.clone())
        }),
        rest: venue_overlay.rest.or_else(|| {
            venue_meta
                .as_ref()
                .and_then(|meta| meta.rest_endpoint.clone())
        }),
        api_key: venue_overlay.api_key,
        secret: venue_overlay.secret,
        passphrase: venue_overlay.passphrase,
        secret_ref_api_key: venue_overlay.secret_ref_api_key,
        secret_ref_secret: venue_overlay.secret_ref_secret,
        secret_ref_passphrase: venue_overlay.secret_ref_passphrase,
        execution_mode,
        capabilities: combined_caps,
        inst_type,
        simulate_execution,
        symbol_catalog,
        data_config,
        execution_config,
    }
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

fn map_venue_type(venue_id: VenueId) -> VenueType {
    match venue_id {
        VenueId::BINANCE => VenueType::Binance,
        VenueId::BINANCE_PREDICTION => VenueType::BinancePrediction,
        VenueId::BITGET => VenueType::Bitget,
        VenueId::BYBIT => VenueType::Bybit,
        VenueId::HYPERLIQUID => VenueType::Hyperliquid,
        VenueId::LIGHTER => VenueType::Lighter,
        VenueId::BACKPACK => VenueType::Backpack,
        VenueId::POLYMARKET => VenueType::Polymarket,
        VenueId::MOCK => VenueType::Mock,
        _ => VenueType::Mock,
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

fn load_instrument_catalog() -> Option<InstrumentCatalog> {
    let path: PathBuf = std::env::var("HFT_INSTRUMENT_CATALOG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("config/instruments.yaml"));

    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            warn!("無法讀取 instrument catalog {:?}: {}", path, err);
            return None;
        }
    };

    match serde_yaml::from_str::<InstrumentCatalogConfig>(&content) {
        Ok(cfg) => Some(InstrumentCatalog::new(cfg)),
        Err(err) => {
            warn!("instrument catalog 解析失敗 {:?}: {}", path, err);
            None
        }
    }
}

fn load_venue_catalog() -> Option<HashMap<VenueId, VenueMeta>> {
    #[derive(Debug, Deserialize)]
    struct VenueCatalogConfig {
        #[serde(default)]
        venues: Vec<VenueMeta>,
    }

    let path: PathBuf = std::env::var("HFT_VENUE_CATALOG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("config/venues.yaml"));

    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            warn!("無法讀取 venue catalog {:?}: {}", path, err);
            return None;
        }
    };

    match serde_yaml::from_str::<VenueCatalogConfig>(&content) {
        Ok(cfg) => {
            let map = cfg
                .venues
                .into_iter()
                .map(|meta| (meta.venue_id, meta))
                .collect();
            Some(map)
        }
        Err(err) => {
            warn!("venue catalog 解析失敗 {:?}: {}", path, err);
            None
        }
    }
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
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs;
    use tempfile::tempdir;

    #[allow(dead_code)]
    fn init_test_tracing() {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::WARN)
            .try_init();
    }

    struct EnvGuard {
        key: &'static str,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            std::env::set_var(key, value);
            Self { key }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.key);
        }
    }

    #[test]
    #[serial]
    fn v1_and_template_configs_are_rejected_without_schema_v2() {
        let missing_version = r#"
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues: []
strategies: []
risk:
  risk_type: Default
"#;
        let err = load_config_from_str(missing_version).expect_err("missing schema_version");
        assert!(err.to_string().contains("schema_version: v2"));

        let v1_version = format!("schema_version: v1\n{missing_version}");
        let err = load_config_from_str(&v1_version).expect_err("v1 schema_version");
        assert!(err.to_string().contains("expected 'v2'"));

        let legacy_templates = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues: []
strategies:
  templates: []
  bindings: []
risk:
  risk_type: Default
"#;
        assert!(
            load_config_from_str(legacy_templates).is_err(),
            "legacy strategy template blocks must be rejected"
        );
    }

    #[test]
    #[serial]
    fn load_v2_config_uses_instrument_catalog() {
        let dir = tempdir().expect("temp dir");
        let catalog_path = dir.path().join("catalog.yaml");
        let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
    rest_endpoint: https://api.binance.com
    ws_public_endpoint: wss://stream.binance.com:9443/ws
    ws_private_endpoint: wss://stream.binance.com:9443/stream
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
"#;
        fs::write(&catalog_path, catalog_yaml).expect("write catalog");
        let _guard = EnvGuard::set(
            "HFT_INSTRUMENT_CATALOG",
            catalog_path.to_str().expect("utf8 path"),
        );

        let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  ack_timeout_ms: 3000
  reconcile_interval_ms: 5000
  auto_cancel_exchange_only: false

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE
    capabilities:
      supports_incremental_book: false
      supports_private_ws: false
      allows_post_only: false
    simulate_execution: false

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

        let shared =
            shared_config::SystemConfig::from_yaml_str(system_yaml).expect("parse shared config");
        assert_eq!(shared.schema_version.as_deref(), Some("v2"));
        let config = load_config_from_str(system_yaml).expect("load config");
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert_eq!(
            venue.ws_public.as_deref(),
            Some("wss://stream.binance.com:9443/ws")
        );
        assert!(venue.capabilities.ws_order_placement);
        assert!(venue.capabilities.use_incremental_books);
        assert_eq!(venue.symbol_catalog.len(), 1);
        assert_eq!(
            venue.symbol_catalog[0]
                .symbol()
                .expect("catalog symbol")
                .as_str(),
            "BTCUSDT"
        );
        assert_eq!(config.strategies.len(), 1);
        assert_eq!(config.strategies[0].symbols[0].as_str(), "BTCUSDT");
    }

    #[test]
    #[serial]
    fn load_v2_config_uses_venue_catalog_when_instrument_catalog_missing() {
        let dir = tempdir().expect("temp dir");
        let venue_catalog_path = dir.path().join("venues.yaml");
        let venue_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
    rest_endpoint: https://api.binance.com
    ws_public_endpoint: wss://stream.binance.com:9443/ws
    ws_private_endpoint: wss://stream.binance.com:9443/stream
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
"#;
        fs::write(&venue_catalog_path, venue_yaml).expect("write venues");
        let _guard = EnvGuard::set(
            "HFT_VENUE_CATALOG",
            venue_catalog_path.to_str().expect("utf8 path"),
        );

        let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE
    capabilities:
      supports_incremental_book: false
      supports_private_ws: false
      allows_post_only: false
    simulate_execution: false

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

        let config = load_config_from_str(system_yaml).expect("load config");
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert_eq!(venue.name, "binance");
        assert_eq!(
            venue.ws_public.as_deref(),
            Some("wss://stream.binance.com:9443/ws")
        );
        assert!(venue.capabilities.ws_order_placement);
        assert!(venue.capabilities.use_incremental_books);
    }

    #[test]
    #[serial]
    fn load_v2_binance_futures_venue_rejects_mock_downgrade() {
        let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance-futures
    venue_type: BINANCE_FUTURES
    symbol_catalog:
      - BTCUSDT@BINANCE_FUTURES
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
    execution_mode: Paper

strategies: []

risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 5000
"#;

        let error = load_config_from_str(system_yaml)
            .expect_err("raw BINANCE_FUTURES v2 venue must fail before conversion");
        let message = error.to_string();
        assert!(message.contains("BINANCE_FUTURES"));
        assert!(message.contains("execution_config.market: usdm"));
    }

    #[test]
    #[serial]
    fn load_v2_config_populates_symbol_catalog_from_instrument_catalog() {
        let dir = tempdir().expect("temp dir");
        let instrument_catalog_path = dir.path().join("inst.yaml");
        let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
  - symbol: ETHUSDT
    venue: BINANCE
    base: ETH
    quote: USDT
    tick_size: 0.01
    lot_size: 0.001
"#;
        fs::write(&instrument_catalog_path, catalog_yaml).expect("write instrument catalog");
        let _inst_guard = EnvGuard::set(
            "HFT_INSTRUMENT_CATALOG",
            instrument_catalog_path.to_str().expect("utf8"),
        );
        let _autofill_guard = EnvGuard::set("HFT_AUTOFILL_SYMBOLS", "1");

        let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    capabilities:
      supports_incremental_book: true

strategies:
  - name: formula_btc
    strategy_type: Formula
    symbols: [BTCUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

        let config = load_config_from_str(system_yaml).expect("load config");
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert_eq!(venue.symbol_catalog.len(), 2);
        let ids: Vec<_> = venue
            .symbol_catalog
            .iter()
            .map(|id| id.symbol().unwrap().as_str().to_string())
            .collect();
        assert!(ids.contains(&"BTCUSDT".to_string()));
        assert!(ids.contains(&"ETHUSDT".to_string()));
    }

    #[test]
    #[serial]
    fn strict_mode_reports_unknown_strategy_symbol() {
        let dir = tempdir().expect("temp dir");
        let instrument_catalog_path = dir.path().join("inst.yaml");
        let catalog_yaml = r#"
venues:
  - venue_id: BINANCE
    name: Binance
instruments:
  - symbol: BTCUSDT
    venue: BINANCE
    base: BTC
    quote: USDT
    tick_size: 0.1
    lot_size: 0.001
"#;
        fs::write(&instrument_catalog_path, catalog_yaml).expect("write instrument catalog");
        let _inst_guard = EnvGuard::set(
            "HFT_INSTRUMENT_CATALOG",
            instrument_catalog_path.to_str().expect("utf8"),
        );
        let _strict_guard = EnvGuard::set("HFT_CONFIG_STRICT", "1");

        let system_yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10

venues:
  - name: binance
    venue_type: BINANCE
    symbol_catalog:
      - BTCUSDT@BINANCE

strategies:
  - name: formula_eth
    strategy_type: Formula
    symbols: [ETHUSDT]
    params:
      kind: formula
      ast:
        Terminal:
          Field: book_imbalance
      max_order_notional: 100
      signal_threshold: 0.1

risk:
  risk_type: Default
  global_position_limit: 1000
  global_notional_limit: 100000
  max_daily_trades: 100
  max_orders_per_second: 10
  staleness_threshold_us: 5000
"#;

        let result = load_config_from_str(system_yaml);
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn load_bstocks_quotes_only_config_preserves_tokenized_risk_boundary() {
        let bstocks_yaml = r#"
schema_version: v2
quotes_only: true
engine:
  queue_capacity: 16384
  stale_us: 500000
  top_n: 10
  ack_timeout_ms: 3000
  reconcile_interval_ms: 5000
  balance_reconcile_tolerance_usd: 1
  auto_cancel_exchange_only: false

venues:
  - name: binance-bstocks
    venue_type: Binance
    ws_public: "wss://stream.binance.com:9443/ws"
    rest: "https://api.binance.com"
    symbol_catalog:
      - TSLABUSDT@BINANCE_TOKENIZED_SECURITIES
      - NVDABUSDT@BINANCE_TOKENIZED_SECURITIES
    capabilities:
      supports_incremental_book: true
      supports_private_ws: true
      allows_post_only: true
    simulate_execution: false

strategies: []

risk:
  risk_type: Default
  global_position_limit: 0.0
  global_notional_limit: 0.0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 5000
  tokenized_securities:
    allow_trading: false
    max_notional_per_symbol: 0.0
    max_asset_class_notional: 0.0
    min_top_depth_usd: 0.0
    max_spread_bps: 0.0
    freeze_on_corporate_action: true
    restricted_jurisdictions:
      - US
"#;

        let config = load_config_from_str(bstocks_yaml).expect("load bstocks config");

        assert!(config.quotes_only);
        assert_eq!(config.venues.len(), 1);
        let venue = &config.venues[0];
        assert_eq!(venue.name, "binance-bstocks");
        assert_eq!(venue.venue_type, VenueType::Binance);
        assert!(venue
            .symbol_catalog
            .iter()
            .all(|id| id.venue_id() == Some(VenueId::BINANCE_TOKENIZED_SECURITIES)));
        assert!(!config.risk.tokenized_securities.allow_trading);
        assert!(config.strategies.is_empty());
    }

    #[test]
    #[serial]
    fn negative_balance_reconciliation_tolerance_is_rejected() {
        let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  balance_reconcile_tolerance_usd: -1
venues: []
strategies: []
risk:
  risk_type: Default
"#;

        let error = load_config_from_str(yaml).expect_err("negative tolerance");
        assert!(error
            .to_string()
            .contains("balance_reconcile_tolerance_usd"));
    }

    #[test]
    #[serial]
    fn invalid_intent_execution_limits_are_rejected() {
        for (field, expected) in [
            ("intent_max_slippage_bps: 0", "intent_max_slippage_bps"),
            ("intent_max_order_notional: 0", "intent_max_order_notional"),
            ("intent_max_order_quantity: 0", "intent_max_order_quantity"),
        ] {
            let yaml = format!(
                r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  {field}
venues: []
strategies: []
risk:
  risk_type: Default
"#
            );
            let error = load_config_from_str(&yaml).expect_err("invalid intent execution limit");
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    #[serial]
    fn unsafe_worker_only_exchange_order_auto_cancel_is_rejected() {
        let yaml = r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
  auto_cancel_exchange_only: true
venues: []
strategies: []
risk:
  risk_type: Default
"#;

        let error = load_config_from_str(yaml).expect_err("unsupported auto-cancel");
        assert!(error.to_string().contains("auto_cancel_exchange_only"));
        assert!(error.to_string().contains("deprecated and unsupported"));
    }

    #[test]
    #[serial]
    fn loads_binance_prediction_with_an_explicit_execution_boundary() {
        let config = load_config_from_str(
            r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 1000000
  top_n: 20
venues:
  - name: binance-prediction
    venue_type: BINANCE_PREDICTION
    rest: https://api.binance.com
    api_key: test-key
    secret: test-secret
    execution_mode: Paper
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
    execution_config:
      wallet_address: "0x1234"
      wallet_id: wallet-1
      account_type: SPOT
      funding_source: CEX
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#,
        )
        .expect("load Binance Prediction config");

        assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
        assert_eq!(
            config.venues[0]
                .execution_config
                .as_ref()
                .and_then(|value| value.get("wallet_id"))
                .and_then(serde_yaml::Value::as_str),
            Some("wallet-1")
        );
    }

    #[test]
    #[serial]
    fn binance_prediction_quotes_example_keeps_execution_disabled() {
        let content =
            include_str!("../../../../config/dev/binance_prediction_quotes_only.yaml.example")
                .replace("${BINANCE_PREDICTION_API_KEY}", "test-key")
                .replace("${BINANCE_PREDICTION_API_SECRET}", "test-secret")
                .replace("REPLACE_WITH_OUTCOME_TOKEN_ID", "112233");
        let config =
            load_config_from_str(&content).expect("load Binance Prediction quotes example");

        assert!(config.quotes_only);
        assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
        assert_eq!(
            config.venues[0].symbol_catalog[0].venue_id(),
            Some(VenueId::BINANCE_PREDICTION)
        );
        assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Paper"));
        assert!(config.strategies.is_empty());
    }

    #[test]
    #[serial]
    fn binance_prediction_live_example_stays_loadable() {
        let content = include_str!("../../../../config/dev/binance_prediction_live.yaml.example")
            .replace("${BINANCE_PREDICTION_API_KEY}", "test-key")
            .replace("${BINANCE_PREDICTION_API_SECRET}", "test-secret")
            .replace("${BINANCE_PREDICTION_WALLET_ADDRESS}", "0x1234")
            .replace("${BINANCE_PREDICTION_WALLET_ID}", "wallet-1");

        let config = load_config_from_str(&content).expect("load Binance Prediction live example");

        assert_eq!(config.venues[0].venue_type, VenueType::BinancePrediction);
        assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Live"));
        assert!(config.strategies.is_empty());
        assert_eq!(config.risk.global_notional_limit, Decimal::ZERO);
    }

    #[test]
    #[serial]
    fn polymarket_examples_keep_token_identity_and_live_fail_closed() {
        let quotes = include_str!("../../../../config/dev/polymarket_quotes_only.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789");
        let quotes = load_config_from_str(&quotes).expect("load Polymarket quotes example");
        assert!(quotes.quotes_only);
        assert_eq!(quotes.venues[0].venue_type, VenueType::Polymarket);
        assert_eq!(
            quotes.venues[0].symbol_catalog[0].venue_id(),
            Some(VenueId::POLYMARKET)
        );

        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa");
        let live = load_config_from_str(&live).expect("load Polymarket live example");
        assert!(!live.quotes_only);
        assert_eq!(live.venues[0].venue_type, VenueType::Polymarket);
        assert_eq!(live.venues[0].execution_mode.as_deref(), Some("Live"));
        assert_eq!(
            live.venues[0].secret.as_deref(),
            Some("not-a-real-private-key")
        );
        assert_eq!(live.engine.intent_max_latency_us, 1_000_000);
        assert!(live.strategies.is_empty());
        assert_eq!(live.risk.global_notional_limit, Decimal::ZERO);
    }

    #[test]
    #[serial]
    fn polymarket_live_requires_explicit_signature_type() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace(
                "      signature_type: \"${POLYMARKET_SIGNATURE_TYPE}\"\n",
                "",
            );

        let error = load_config_from_str(&live).expect_err("missing signature_type");

        assert!(error.to_string().contains("signature_type"));
    }

    #[test]
    #[serial]
    fn retired_runtime_venues_are_rejected() {
        let base = include_str!("../../../../config/dev/polymarket_quotes_only.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789");

        for venue in ["Hyperliquid", "Lighter", "Backpack"] {
            let content = base.replace("venue_type: Polymarket", &format!("venue_type: {venue}"));
            let error = load_config_from_str(&content).expect_err("retired runtime venue");
            assert!(error.to_string().contains("retired runtime adapter"));
        }
    }

    #[test]
    #[serial]
    fn unknown_execution_mode_is_rejected() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
            .replace("execution_mode: Live", "execution_mode: Lvie");

        let error = load_config_from_str(&live).expect_err("unknown execution_mode");

        assert!(error.to_string().contains("execution_mode"));
        assert!(error.to_string().contains("Lvie"));
    }

    #[test]
    #[serial]
    fn execution_mode_is_case_insensitive() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
            .replace("execution_mode: Live", "execution_mode: lIvE");

        let config = load_config_from_str(&live).expect("case-insensitive execution_mode");

        assert_eq!(config.venues[0].execution_mode.as_deref(), Some("Live"));
    }

    #[test]
    #[serial]
    fn testnet_execution_mode_remains_available_for_supported_venues() {
        let config = load_config_from_str(
            r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues:
  - name: binance-test
    venue_type: BINANCE
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
  - name: binance-prediction-test
    venue_type: BINANCE_PREDICTION
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
  - name: bybit-test
    venue_type: BYBIT
    execution_mode: tEsTnEt
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#,
        )
        .expect("supported Testnet mode");

        assert_eq!(config.venues.len(), 3);
        assert!(config
            .venues
            .iter()
            .all(|venue| venue.execution_mode.as_deref() == Some("Testnet")));
    }

    #[test]
    #[serial]
    fn polymarket_testnet_execution_mode_is_rejected() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
            .replace("execution_mode: Live", "execution_mode: Testnet");

        let error = load_config_from_str(&live).expect_err("Polymarket Testnet");

        assert!(error
            .to_string()
            .contains("Polymarket does not support Testnet"));
    }

    #[test]
    #[serial]
    fn polymarket_live_cannot_skip_reconciliation_via_simulation_flag() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace("${POLYMARKET_SIGNATURE_TYPE}", "eoa")
            .replace("simulate_execution: false", "simulate_execution: true");

        let error = load_config_from_str(&live).expect_err("ambiguous Live simulation flag");

        assert!(error.to_string().contains("simulate_execution=true"));
    }

    #[test]
    #[serial]
    fn polymarket_live_rejects_unexpanded_signature_type() {
        let live = include_str!("../../../../config/dev/polymarket_live.yaml.example")
            .replace("${POLYMARKET_TOKEN_ID}", "123456789")
            .replace("${POLYMARKET_PRIVATE_KEY}", "not-a-real-private-key")
            .replace(
                "${POLYMARKET_SIGNATURE_TYPE}",
                "${secret:polymarket::signature_type}",
            );

        let error = load_config_from_str(&live).expect_err("unexpanded signature_type");

        assert!(error.to_string().contains("signature_type"));
    }

    #[test]
    #[serial]
    fn retired_secret_ref_credential_indirection_is_rejected() {
        for field in [
            "secret_ref_api_key: BITGET_API_KEY",
            "secret_ref_secret: BITGET_SECRET",
            "secret_ref_passphrase: BITGET_PASSPHRASE",
        ] {
            let content = format!(
                r#"
schema_version: v2
engine:
  queue_capacity: 1024
  stale_us: 5000
  top_n: 10
venues:
  - name: bitget-paper
    venue_type: BITGET
    execution_mode: Paper
    {field}
    capabilities:
      ws_order_placement: false
      snapshot_crc: false
      all_in_one_topics: false
      private_ws_heartbeat: false
risk:
  risk_type: Default
  global_position_limit: 0
  global_notional_limit: 0
  max_daily_trades: 0
  max_orders_per_second: 0
  staleness_threshold_us: 0
strategies: []
"#
            );

            let error =
                load_config_from_str(&content).expect_err("retired secret_ref_* must fail closed");
            assert!(error.to_string().contains("secret_ref_*"));
        }
    }

    #[test]
    #[serial]
    fn prod_bybit_strategy_b_v2_stressed_paper_yaml_deserializes_with_expected_stress_profile() {
        let yaml = include_str!("../../../../config/prod/bybit_strategy_b_v2_stressed_paper.yaml");
        let shared_cfg = shared_config::SystemConfig::from_yaml_str(yaml)
            .expect("parse shared SystemConfig from stressed paper template");
        assert_eq!(shared_cfg.schema_version.as_deref(), Some("v2"));

        let cfg =
            load_config_from_str(yaml).expect("load runtime SystemConfig from stressed paper yaml");
        assert!(
            cfg.quotes_only,
            "template must start quotes_only until signed activation"
        );
        assert!(cfg.strategies.is_empty());
        assert_eq!(cfg.venues.len(), 1);

        let venue = &cfg.venues[0];
        assert_eq!(venue.name, "bybit");
        assert_eq!(venue.account_id.as_deref(), Some("bybit_linear_paper"));
        assert_eq!(venue.venue_type, VenueType::Bybit);
        assert_eq!(venue.inst_type.as_deref(), Some("linear"));
        assert_eq!(
            venue.ws_public.as_deref(),
            Some("wss://stream.bybit.com/v5/public/linear")
        );
        assert_eq!(venue.rest.as_deref(), Some("https://api.bybit.com"));
        assert!(venue.ws_private.is_none());
        assert!(venue.api_key.is_none());
        assert!(venue.secret.is_none());
        assert!(venue.passphrase.is_none());
        assert_eq!(venue.execution_mode.as_deref(), Some("Paper"));
        assert!(venue.simulate_execution);
        assert!(!venue.capabilities.supports_private_ws);
        assert_eq!(venue.symbol_catalog.len(), 36);
        assert!(venue
            .symbol_catalog
            .iter()
            .any(|id| id.0 == "BTCUSDT@BYBIT_LINEAR"));

        let data_map = venue
            .data_config
            .as_ref()
            .and_then(serde_yaml::Value::as_mapping)
            .expect("data_config mapping");
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("depth_levels".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("subscribe_kline_1m".into()))
                .and_then(serde_yaml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            data_map
                .get(serde_yaml::Value::String("warmup_kline_1m_bars".into()))
                .and_then(serde_yaml::Value::as_u64),
            Some(1500)
        );

        let tt = super::super::execution_registry::parse_trade_through_paper_config(
            venue.execution_config.as_ref(),
        )
        .expect("valid trade_through YAML config")
        .expect("TradeThroughPaperConfig parsed from execution_config");
        assert_eq!(tt.fill_delay_ms, 250);
        assert_eq!(tt.cancel_delay_ms, 250);
        assert!(tt.post_only_reject_on_cross);
        assert!(tt.strict_trade_through);
        assert_eq!(tt.maker_fee_bps, Decimal::new(20, 1));
        assert_eq!(tt.taker_fee_bps, Decimal::new(55, 1));
        assert_eq!(
            tt.fill_model,
            super::super::TradeThroughFillModel::PowerProbPartial {
                queue_ahead_usd: Decimal::from(5_000),
                power: 2,
            }
        );
        assert_eq!(tt.min_partial_fill_notional_usd, Decimal::from(5));
        assert_eq!(tt.burst_extra_delay_ms, 500);
        assert_eq!(tt.burst_trade_rate_per_sec, 20);
        assert_eq!(tt.burst_feed_lag_threshold_ms, 120);
        assert!((tt.feed_lag_delay_multiplier - 1.5).abs() < 1e-12);
        assert_eq!(tt.max_burst_extra_delay_ms, 1_500);

        assert_eq!(cfg.risk.risk_type, "Enhanced");
        assert_eq!(cfg.risk.global_notional_limit, Decimal::from(1_000));
        assert_eq!(cfg.risk.starting_balance, Some(Decimal::from(1_000)));
        assert_eq!(cfg.risk.max_concurrent_positions, Some(4));
        assert_eq!(
            cfg.risk.max_pending_order_notional,
            Some(Decimal::from(9_000))
        );
        let enhanced = cfg.risk.enhanced.as_ref().expect("enhanced risk settings");
        assert!(enhanced.circuit_breaker_enabled);
        assert_eq!(enhanced.cb_consecutive_losses, 0);
    }
}
