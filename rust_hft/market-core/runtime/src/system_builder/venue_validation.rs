use super::{SystemConfig, VenueConfig, VenueType};
use hft_core::{HftError, HftResult, InstrumentSpec, VenueId};
use ports::AccountExecutionEnvironment;
use std::collections::HashMap;
use tracing::warn;

pub(super) fn venue_type_to_venue_id(venue_type: &VenueType) -> VenueId {
    match venue_type {
        VenueType::Binance => VenueId::BINANCE,
        VenueType::BinancePrediction => VenueId::BINANCE_PREDICTION,
        VenueType::Bitget => VenueId::BITGET,
        VenueType::Bybit => VenueId::BYBIT,
        VenueType::Hyperliquid => VenueId::HYPERLIQUID,
        VenueType::Lighter => VenueId::LIGHTER,
        VenueType::Backpack => VenueId::BACKPACK,
        VenueType::Polymarket => VenueId::POLYMARKET,
        VenueType::Mock => VenueId::MOCK,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BinanceMarketIdentity {
    Spot,
    Usdm,
}

#[cfg(any(
    feature = "adapter-binance-data",
    feature = "adapter-binance-execution",
    feature = "adapter-bybit-execution"
))]
pub(super) fn execution_config_value<'a>(
    execution_config: Option<&'a serde_yaml::Value>,
    key: &str,
) -> Option<&'a str> {
    execution_config?
        .as_mapping()?
        .get(serde_yaml::Value::String(key.to_string()))?
        .as_str()
}

pub(super) fn parse_binance_market_selector(
    value: &str,
    field: &str,
) -> Result<BinanceMarketIdentity, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "spot" | "binance" | "binance_spot" | "binance-spot" => Ok(BinanceMarketIdentity::Spot),
        "usdm" | "usd-m" | "usd_m" | "binance_usdm" | "binance-usdm" => {
            Ok(BinanceMarketIdentity::Usdm)
        }
        _ => Err(format!(
            "unsupported Binance {field} '{value}'; expected spot or usdm"
        )),
    }
}

pub(super) fn binance_execution_market(
    execution_config: Option<&serde_yaml::Value>,
) -> Result<BinanceMarketIdentity, String> {
    let Some(config) = execution_config else {
        return Ok(BinanceMarketIdentity::Spot);
    };
    let Some(mapping) = config.as_mapping() else {
        return Err("Binance execution_config must be a mapping".to_string());
    };

    let mut selected = None;
    for field in ["market", "market_type"] {
        let Some(value) = mapping.get(serde_yaml::Value::String(field.to_string())) else {
            continue;
        };
        let value = value
            .as_str()
            .ok_or_else(|| format!("Binance execution_config.{field} must be a string"))?;
        let market = parse_binance_market_selector(value, field)?;
        if let Some(previous) = selected {
            if previous != market {
                return Err(
                    "Binance execution_config.market and market_type select different markets"
                        .to_string(),
                );
            }
        } else {
            selected = Some(market);
        }
    }
    Ok(selected.unwrap_or(BinanceMarketIdentity::Spot))
}

pub(super) fn binance_data_market(venue: &VenueConfig) -> Result<BinanceMarketIdentity, String> {
    if venue.venue_type != VenueType::Binance {
        return Ok(BinanceMarketIdentity::Spot);
    }

    let execution_market = binance_execution_market(venue.execution_config.as_ref())?;
    let explicit_execution_market = venue
        .execution_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|mapping| {
            mapping.contains_key(serde_yaml::Value::String("market".to_string()))
                || mapping.contains_key(serde_yaml::Value::String("market_type".to_string()))
        });
    let Some(inst_type) = venue.inst_type.as_deref() else {
        return Ok(execution_market);
    };
    let data_market = parse_binance_market_selector(inst_type, "inst_type")?;
    if explicit_execution_market && execution_market != data_market {
        return Err(
            "Binance execution_config market and venue inst_type select different markets"
                .to_string(),
        );
    }
    Ok(data_market)
}

/// Validates optional `data_config.wire_protocol` (`"json"` | `"sbe"`).
/// Returns `Ok(Some(api_key))` when Binance Spot SBE streaming is selected and properly
/// configured, `Ok(None)` for default JSON, or `Err` fail-closed on invalid protocol, USD-M,
/// or missing Ed25519 API key.
pub(super) fn parse_binance_sbe_api_key(venue: &VenueConfig) -> Result<Option<String>, String> {
    if venue.venue_type != VenueType::Binance {
        return Ok(None);
    }
    let Some(mapping) = venue
        .data_config
        .as_ref()
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return Ok(None);
    };
    let Some(protocol_val) = mapping.get(serde_yaml::Value::String("wire_protocol".to_string()))
    else {
        return Ok(None);
    };
    let protocol = protocol_val
        .as_str()
        .ok_or_else(|| "Binance data_config.wire_protocol must be a string".to_string())?;
    match protocol.trim().to_ascii_lowercase().as_str() {
        "" | "json" => Ok(None),
        "sbe" => {
            if binance_data_market(venue)? == BinanceMarketIdentity::Usdm {
                return Err(
                    "Binance data_config.wire_protocol=sbe is Spot-only and cannot be used with USD-M"
                        .to_string(),
                );
            }
            let explicit_key = mapping
                .get(serde_yaml::Value::String("sbe_api_key".to_string()))
                .and_then(serde_yaml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let fallback_key = venue
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let api_key = explicit_key.or(fallback_key).ok_or_else(|| {
                "Binance data_config.wire_protocol=sbe requires data_config.sbe_api_key or venue api_key"
                    .to_string()
            })?;
            Ok(Some(api_key.to_string()))
        }
        other => Err(format!(
            "unsupported Binance data_config.wire_protocol '{other}'; expected json or sbe"
        )),
    }
}

pub(super) fn validate_binance_market_config(venue: &VenueConfig) -> Result<(), String> {
    if venue.venue_type != VenueType::Binance {
        return Ok(());
    }
    let market = binance_data_market(venue)?;
    let _ = parse_binance_sbe_api_key(venue)?;
    let expected_venue = match market {
        BinanceMarketIdentity::Spot => VenueId::BINANCE,
        BinanceMarketIdentity::Usdm => VenueId::BINANCE_FUTURES,
    };
    for instrument_id in &venue.symbol_catalog {
        let Some((_, catalog_venue)) = instrument_id.split() else {
            continue;
        };
        if catalog_venue == VenueId::BINANCE_FUTURES && expected_venue != VenueId::BINANCE_FUTURES {
            return Err(format!(
                "Binance catalog instrument {:?} requires USD-M market identity",
                instrument_id
            ));
        }
        if expected_venue == VenueId::BINANCE_FUTURES
            && !matches!(
                catalog_venue,
                VenueId::BINANCE | VenueId::BINANCE_SPOT | VenueId::BINANCE_FUTURES
            )
        {
            return Err(format!(
                "Binance USD-M market cannot subscribe to catalog instrument {:?}",
                instrument_id
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_shared_portfolio_market_scope(config: &SystemConfig) -> HftResult<()> {
    let mut has_binance_usdm = false;
    let mut has_other_market = false;
    for venue in &config.venues {
        let venue_id = venue_config_to_market_venue_id(venue).map_err(HftError::Config)?;
        if venue_id == VenueId::BINANCE_FUTURES {
            has_binance_usdm = true;
        } else {
            has_other_market = true;
        }
    }
    if has_binance_usdm && has_other_market {
        return Err(HftError::Config(
            "shared portfolio ledger cannot combine Binance USD-M with another market; split the runtime market scope"
                .to_string(),
        ));
    }
    Ok(())
}

pub(super) fn bybit_is_linear(venue: &VenueConfig) -> Result<bool, String> {
    if venue.venue_type != VenueType::Bybit {
        return Ok(false);
    }
    match venue
        .inst_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("spot") => Ok(false),
        Some("linear" | "usdt" | "perp" | "usdt-perp" | "linear_perp") => Ok(true),
        Some(other) => Err(format!(
            "unsupported Bybit inst_type '{other}'; expected spot or linear"
        )),
    }
}

pub(super) fn venue_config_to_execution_venue_id(venue: &VenueConfig) -> Result<VenueId, String> {
    if venue.venue_type == VenueType::Binance
        && binance_execution_market(venue.execution_config.as_ref())? == BinanceMarketIdentity::Usdm
    {
        Ok(VenueId::BINANCE_FUTURES)
    } else if venue.venue_type == VenueType::Bybit && bybit_is_linear(venue)? {
        Ok(VenueId::BYBIT_LINEAR)
    } else {
        Ok(venue_type_to_venue_id(&venue.venue_type))
    }
}

pub(super) fn venue_config_to_market_venue_id(venue: &VenueConfig) -> Result<VenueId, String> {
    if venue.venue_type == VenueType::Binance
        && binance_data_market(venue)? == BinanceMarketIdentity::Usdm
    {
        Ok(VenueId::BINANCE_FUTURES)
    } else if venue.venue_type == VenueType::Bybit && bybit_is_linear(venue)? {
        Ok(VenueId::BYBIT_LINEAR)
    } else {
        Ok(venue_type_to_venue_id(&venue.venue_type))
    }
}

pub(super) fn bind_execution_account_environments(
    config: &SystemConfig,
    execution_client_accounts: &[Option<hft_core::AccountId>],
    execution_client_venues: &[VenueId],
    account_to_client: &HashMap<hft_core::AccountId, usize>,
) -> HashMap<hft_core::AccountId, AccountExecutionEnvironment> {
    execution_client_accounts
        .iter()
        .enumerate()
        .filter_map(|(client_idx, account)| {
            let account = account.as_ref()?;
            if account_to_client.get(account) != Some(&client_idx) {
                return None;
            }
            let client_venue = *execution_client_venues.get(client_idx)?;
            let mut matching_venues = config.venues.iter().filter(|venue| {
                venue.account_id.as_deref() == Some(account.0.as_str())
                    && venue_config_to_execution_venue_id(venue).ok() == Some(client_venue)
            });
            let venue = matching_venues.next()?;
            if matching_venues.next().is_some() {
                warn!(account_id = %account.0, "duplicate account environment binding rejected");
                return None;
            }
            let environment = match venue.execution_mode.as_deref() {
                Some(mode) if mode.eq_ignore_ascii_case("testnet") => {
                    AccountExecutionEnvironment::Testnet
                }
                Some(mode) if mode.eq_ignore_ascii_case("live") => {
                    AccountExecutionEnvironment::Live
                }
                _ => return None,
            };
            Some((account.clone(), environment))
        })
        .collect()
}

pub(super) fn quotes_only_enabled(config: &SystemConfig) -> bool {
    let quotes_only_env = std::env::var("HFT_QUOTES_ONLY")
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE"))
        .unwrap_or(false);
    config.quotes_only || quotes_only_env
}

pub(super) fn requires_authoritative_balance_reconciliation(config: &SystemConfig) -> bool {
    !quotes_only_enabled(config)
        && config.venues.iter().any(|venue| {
            !venue.simulate_execution
                && venue
                    .execution_mode
                    .as_deref()
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("live"))
        })
}

pub(super) fn validate_market_data_plans(
    plans: &[(VenueType, String, Vec<InstrumentSpec>)],
) -> HftResult<()> {
    for (venue_type, venue_name, instruments) in plans {
        if instruments.is_empty() {
            continue;
        }
        let (feature, enabled) = match venue_type {
            VenueType::Bitget => ("adapter-bitget-data", cfg!(feature = "adapter-bitget-data")),
            VenueType::Binance => (
                "adapter-binance-data",
                cfg!(feature = "adapter-binance-data"),
            ),
            VenueType::BinancePrediction => (
                "adapter-binance-prediction-data",
                cfg!(feature = "adapter-binance-prediction-data"),
            ),
            VenueType::Bybit => ("adapter-bybit-data", cfg!(feature = "adapter-bybit-data")),
            VenueType::Polymarket => (
                "adapter-polymarket-data",
                cfg!(feature = "adapter-polymarket-data"),
            ),
            VenueType::Mock => ("adapter-mock-data", cfg!(feature = "adapter-mock-data")),
            VenueType::Hyperliquid | VenueType::Lighter | VenueType::Backpack => {
                return Err(HftError::Config(format!(
                    "market data for venue '{venue_name}' ({venue_type:?}) is not implemented"
                )));
            }
        };
        if !enabled {
            return Err(HftError::Config(format!(
                "market data for venue '{venue_name}' ({venue_type:?}) requires feature '{feature}'"
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "adapter-binance-prediction-data")]
pub(super) fn parse_binance_prediction_market_config(
    venue: &VenueType,
    venue_cfg: Option<&VenueConfig>,
) -> HftResult<adapter_binance_prediction_data::BinancePredictionMarketDataConfig> {
    if *venue != VenueType::BinancePrediction {
        return Err(HftError::Config(
            "Binance Prediction market config was requested for another venue".to_string(),
        ));
    }
    let venue_cfg = venue_cfg.ok_or_else(|| {
        HftError::Config("Binance Prediction market data requires venue config".to_string())
    })?;
    let mut config: adapter_binance_prediction_data::BinancePredictionMarketDataConfig = venue_cfg
        .data_config
        .clone()
        .ok_or_else(|| {
            HftError::Config(
                "Binance Prediction market data requires data_config.outcomes".to_string(),
            )
        })
        .and_then(|value| {
            serde_yaml::from_value(value).map_err(|error| HftError::Config(error.to_string()))
        })?;
    config.api_key = venue_cfg.api_key.clone().unwrap_or_default();
    config.api_secret = venue_cfg.secret.clone().unwrap_or_default();
    if let Some(rest) = &venue_cfg.rest {
        config.rest_base_url = rest.clone();
    }
    Ok(config)
}

#[cfg(feature = "adapter-binance-data")]
pub(super) fn parse_binance_capabilities(
    venue_cfg: &VenueConfig,
) -> adapter_binance_data::capabilities::BinanceCapabilities {
    let mut caps = adapter_binance_data::capabilities::BinanceCapabilities::default();

    // 從 data_config 讀取配置（如果提供）
    if let Some(value) = venue_cfg.data_config.clone() {
        if let Ok(mapping) = serde_yaml::from_value::<serde_yaml::Mapping>(value) {
            if let Some(v) = mapping
                .get("snapshot_crc")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.snapshot_crc = v;
            }
            if let Some(v) = mapping
                .get("rest_fallback")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.rest_fallback = v;
            }
            if let Some(v) = mapping
                .get("auto_reconnect")
                .and_then(|v| serde_yaml::from_value(v.clone()).ok())
            {
                caps.auto_reconnect = v;
            }
        }
    }

    caps
}
