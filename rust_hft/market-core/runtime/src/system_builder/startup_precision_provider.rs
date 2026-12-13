//! Startup exchange-info precision providers and bundle precision contracts.
//!
//! Fetches authoritative `InstrumentPrecision` from live CEX exchange-info endpoints
//! (`Bybit Linear`, `Binance USD-M`, `Binance Spot`) or converts signed bundle expectations
//! into exact `Decimal` / `InstrumentPrecision` values with zero `f64` truncation.

#![forbid(unsafe_code)]

use super::venue_validation::{
    venue_config_to_execution_venue_id, venue_config_to_market_venue_id,
};
use super::VenueConfig;
use account_ledger::LedgerInstrument;
use async_trait::async_trait;
use hft_core::{
    AssetClass, HftError, HftResult, InstrumentPrecision, LotQty, LotSize, ProductType,
    RoundingMode, Symbol, TickPrice, TickSize, VenueId,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use shared_instrument::{InstrumentCatalog, InstrumentId, InstrumentMeta};
use std::collections::BTreeMap;
use std::str::FromStr;

#[cfg(feature = "adapter-bybit-data")]
const DEFAULT_BYBIT_REST_URL: &str = "https://api.bybit.com";
const DEFAULT_BINANCE_SPOT_REST_URL: &str = "https://api.binance.com";
const DEFAULT_REST_TIMEOUT_MS: u64 = 10_000;

/// Authoritative exchange-info precision fetcher consulted at runtime startup.
#[async_trait]
pub trait StartupPrecisionProvider: Send + Sync {
    async fn fetch_precisions(
        &self,
        venue: VenueId,
        rest_base_url: Option<&str>,
        symbols: &[Symbol],
    ) -> HftResult<Vec<(Symbol, InstrumentPrecision)>>;
}

/// Live REST precision provider backed by Monday's CEX exchange-info parsers.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveExchangeInfoPrecisionProvider;

impl LiveExchangeInfoPrecisionProvider {
    pub fn supports_venue(venue: VenueId) -> bool {
        matches!(
            venue,
            VenueId::BINANCE | VenueId::BINANCE_SPOT | VenueId::BINANCE_TOKENIZED_SECURITIES
        ) || (cfg!(feature = "adapter-bybit-data") && venue == VenueId::BYBIT_LINEAR)
            || (cfg!(feature = "adapter-binance-data") && venue == VenueId::BINANCE_FUTURES)
    }
}

#[async_trait]
impl StartupPrecisionProvider for LiveExchangeInfoPrecisionProvider {
    async fn fetch_precisions(
        &self,
        venue: VenueId,
        rest_base_url: Option<&str>,
        symbols: &[Symbol],
    ) -> HftResult<Vec<(Symbol, InstrumentPrecision)>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        match venue {
            #[cfg(feature = "adapter-bybit-data")]
            VenueId::BYBIT_LINEAR => {
                let base_url = rest_base_url
                    .unwrap_or(DEFAULT_BYBIT_REST_URL)
                    .trim_end_matches('/')
                    .to_string();
                let client =
                    integration::http::HttpClient::new(integration::http::HttpClientConfig {
                        base_url,
                        timeout_ms: DEFAULT_REST_TIMEOUT_MS,
                        user_agent: "monday-startup-metadata-gate/1.0".to_string(),
                    })
                    .map_err(|error| {
                        HftError::Network(format!("Bybit startup precision HTTP init: {error}"))
                    })?;
                let response = client
                    .get(
                        "/v5/market/instruments-info?category=linear&limit=1000",
                        None,
                    )
                    .await
                    .map_err(|error| {
                        HftError::Network(format!("Bybit linear instruments-info request: {error}"))
                    })?;
                if !response.status().is_success() {
                    return Err(HftError::Network(format!(
                        "Bybit linear instruments-info HTTP {}",
                        response.status()
                    )));
                }
                let body = response.text().await.map_err(|error| {
                    HftError::Network(format!("Bybit linear instruments-info body read: {error}"))
                })?;
                adapter_bybit_data::parse_linear_instruments_info_precisions(&body, symbols)
            }
            #[cfg(feature = "adapter-binance-data")]
            VenueId::BINANCE_FUTURES => {
                let client = match rest_base_url {
                    Some(url) => {
                        adapter_binance_data::BinanceRestClient::with_base_url(url).with_usdm()
                    }
                    None => adapter_binance_data::BinanceRestClient::new().with_usdm(),
                };
                let parsed = client.get_usdm_symbol_precisions(symbols).await?;
                parsed
                    .into_iter()
                    .map(|entry| {
                        let sym = Symbol::new(&entry.symbol);
                        let prec = entry.to_instrument_precision().map_err(|error| {
                            HftError::Parse(format!(
                                "Binance USD-M startup precision conversion for {sym}: {error}"
                            ))
                        })?;
                        Ok((sym, prec))
                    })
                    .collect()
            }
            VenueId::BINANCE | VenueId::BINANCE_SPOT | VenueId::BINANCE_TOKENIZED_SECURITIES => {
                let base_url = rest_base_url
                    .unwrap_or(DEFAULT_BINANCE_SPOT_REST_URL)
                    .trim_end_matches('/')
                    .to_string();
                let client =
                    integration::http::HttpClient::new(integration::http::HttpClientConfig {
                        base_url,
                        timeout_ms: DEFAULT_REST_TIMEOUT_MS,
                        user_agent: "monday-startup-metadata-gate/1.0".to_string(),
                    })
                    .map_err(|error| {
                        HftError::Network(format!(
                            "Binance Spot startup precision HTTP init: {error}"
                        ))
                    })?;
                let response = client
                    .get("/api/v3/exchangeInfo", None)
                    .await
                    .map_err(|error| {
                        HftError::Network(format!("Binance Spot exchangeInfo request: {error}"))
                    })?;
                if !response.status().is_success() {
                    return Err(HftError::Network(format!(
                        "Binance Spot exchangeInfo HTTP {}",
                        response.status()
                    )));
                }
                let body = response.text().await.map_err(|error| {
                    HftError::Network(format!("Binance Spot exchangeInfo body read: {error}"))
                })?;
                parse_binance_spot_exchange_info_precisions(&body, symbols)
            }
            other => Err(HftError::Config(format!(
                "no live exchange-info precision fetcher available for venue {other}"
            ))),
        }
    }
}

/// Precision contract expected by a signed `RuntimeBundle` / `SignedDeploymentEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundlePrecisionExpectation {
    pub venue: VenueId,
    pub symbol: Symbol,
    pub tick_size: Decimal,
    pub lot_size: Decimal,
    pub min_order_qty: Option<Decimal>,
    pub min_notional: Option<Decimal>,
}

impl BundlePrecisionExpectation {
    pub fn to_instrument_precision(&self) -> HftResult<InstrumentPrecision> {
        let tick_size = TickSize::from_decimal(self.tick_size).map_err(|error| {
            HftError::Config(format!(
                "bundle precision {}:{} invalid tick_size {}: {error}",
                self.venue, self.symbol, self.tick_size
            ))
        })?;
        let lot_size = LotSize::from_decimal(self.lot_size).map_err(|error| {
            HftError::Config(format!(
                "bundle precision {}:{} invalid lot_size {}: {error}",
                self.venue, self.symbol, self.lot_size
            ))
        })?;
        let min_order_qty = self.min_order_qty.unwrap_or(self.lot_size);
        if min_order_qty <= Decimal::ZERO {
            return Err(HftError::Config(format!(
                "bundle precision {}:{} min_order_qty must be positive, got {}",
                self.venue, self.symbol, min_order_qty
            )));
        }
        let min_order_lots = lot_size
            .quantize_steps(min_order_qty, RoundingMode::Ceil)
            .map(LotQty::from_lots)
            .map_err(|error| {
                HftError::Config(format!(
                    "bundle precision {}:{} invalid min_order_qty: {error}",
                    self.venue, self.symbol
                ))
            })?;
        let min_notional = self.min_notional.unwrap_or(Decimal::ZERO);
        if min_notional < Decimal::ZERO {
            return Err(HftError::Config(format!(
                "bundle precision {}:{} min_notional cannot be negative, got {}",
                self.venue, self.symbol, min_notional
            )));
        }
        InstrumentPrecision::new(
            tick_size,
            lot_size,
            min_order_lots,
            None,
            min_notional,
            None,
        )
        .map_err(|error| {
            HftError::Config(format!(
                "bundle precision {}:{} failed InstrumentPrecision validation: {error}",
                self.venue, self.symbol
            ))
        })
    }
}

#[derive(Debug, Deserialize)]
struct BinanceSpotExchangeInfoResponse {
    symbols: Option<Vec<BinanceSpotSymbolEntry>>,
}

#[derive(Debug, Deserialize)]
struct BinanceSpotSymbolEntry {
    symbol: String,
    status: Option<String>,
    filters: Option<Vec<BinanceSpotFilter>>,
}

#[derive(Debug, Deserialize)]
struct BinanceSpotFilter {
    #[serde(rename = "filterType")]
    filter_type: String,
    #[serde(rename = "tickSize")]
    tick_size: Option<String>,
    #[serde(rename = "stepSize")]
    step_size: Option<String>,
    #[serde(rename = "minQty")]
    min_qty: Option<String>,
    #[serde(rename = "maxQty")]
    max_qty: Option<String>,
    #[serde(rename = "minNotional")]
    min_notional: Option<String>,
}

/// Parses Binance Spot `/api/v3/exchangeInfo` JSON into exact `InstrumentPrecision` values
/// with zero `f64` conversion.
pub fn parse_binance_spot_exchange_info_precisions(
    body: &str,
    symbols: &[Symbol],
) -> HftResult<Vec<(Symbol, InstrumentPrecision)>> {
    let parsed: BinanceSpotExchangeInfoResponse = serde_json::from_str(body).map_err(|error| {
        HftError::Serialization(format!("Binance Spot exchangeInfo parse: {error}"))
    })?;
    let entries = parsed.symbols.ok_or_else(|| {
        HftError::Parse("Binance Spot exchangeInfo missing symbols array".to_string())
    })?;
    let mut by_symbol = BTreeMap::new();
    for entry in &entries {
        by_symbol.insert(entry.symbol.as_str(), entry);
    }
    let mut out = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        let sym = symbol.as_str();
        let entry = by_symbol.get(sym).copied().ok_or_else(|| {
            HftError::Parse(format!(
                "Binance Spot exchangeInfo missing required symbol {sym}"
            ))
        })?;
        if let Some(status) = entry.status.as_deref() {
            if status != "TRADING" {
                return Err(HftError::Parse(format!(
                    "Binance Spot symbol {sym} has status '{status}', expected TRADING"
                )));
            }
        }
        let filters = entry.filters.as_deref().ok_or_else(|| {
            HftError::Parse(format!("Binance Spot symbol {sym} missing filters array"))
        })?;
        let price_filter = filters
            .iter()
            .find(|f| f.filter_type == "PRICE_FILTER")
            .ok_or_else(|| {
                HftError::Parse(format!("Binance Spot symbol {sym} missing PRICE_FILTER"))
            })?;
        let lot_filter = filters
            .iter()
            .find(|f| f.filter_type == "LOT_SIZE")
            .ok_or_else(|| {
                HftError::Parse(format!("Binance Spot symbol {sym} missing LOT_SIZE"))
            })?;
        let notional_filter = filters
            .iter()
            .find(|f| f.filter_type == "NOTIONAL" || f.filter_type == "MIN_NOTIONAL")
            .ok_or_else(|| {
                HftError::Parse(format!(
                    "Binance Spot symbol {sym} missing NOTIONAL/MIN_NOTIONAL"
                ))
            })?;
        let tick_dec =
            parse_exact_positive_decimal(sym, "tickSize", price_filter.tick_size.as_deref())?;
        let step_dec =
            parse_exact_positive_decimal(sym, "stepSize", lot_filter.step_size.as_deref())?;
        let min_qty_dec =
            parse_exact_positive_decimal(sym, "minQty", lot_filter.min_qty.as_deref())?;
        let min_notional_dec = parse_exact_positive_decimal(
            sym,
            "minNotional",
            notional_filter.min_notional.as_deref(),
        )?;
        let tick_size = TickSize::from_decimal(tick_dec)
            .map_err(|error| HftError::Parse(format!("Binance Spot {sym} tickSize: {error}")))?;
        let lot_size = LotSize::from_decimal(step_dec)
            .map_err(|error| HftError::Parse(format!("Binance Spot {sym} stepSize: {error}")))?;
        let min_order_lots = lot_size
            .quantize_steps(min_qty_dec, RoundingMode::Ceil)
            .map(LotQty::from_lots)
            .map_err(|error| HftError::Parse(format!("Binance Spot {sym} minQty: {error}")))?;
        let max_order_lots = match lot_filter.max_qty.as_deref() {
            Some(raw) => {
                let max_qty = parse_exact_positive_decimal(sym, "maxQty", Some(raw))?;
                Some(
                    lot_size
                        .quantize_steps(max_qty, RoundingMode::Floor)
                        .map(LotQty::from_lots)
                        .map_err(|error| {
                            HftError::Parse(format!("Binance Spot {sym} maxQty: {error}"))
                        })?,
                )
            }
            None => None,
        };
        let precision = InstrumentPrecision::new(
            tick_size,
            lot_size,
            min_order_lots,
            max_order_lots,
            min_notional_dec,
            None,
        )
        .map_err(|error| HftError::Parse(format!("Binance Spot {sym} precision: {error}")))?;
        out.push((symbol.clone(), precision));
    }
    Ok(out)
}

fn parse_exact_positive_decimal(
    symbol: &str,
    field: &str,
    raw: Option<&str>,
) -> HftResult<Decimal> {
    let raw =
        raw.ok_or_else(|| HftError::Parse(format!("Binance Spot {symbol} missing {field}")))?;
    if raw.is_empty() || raw.trim() != raw {
        return Err(HftError::Parse(format!(
            "Binance Spot {symbol} {field} '{raw}' is empty or has whitespace"
        )));
    }
    let value = Decimal::from_str(raw).map_err(|error| {
        HftError::Parse(format!("Binance Spot {symbol} {field} '{raw}': {error}"))
    })?;
    if value <= Decimal::ZERO {
        return Err(HftError::Parse(format!(
            "Binance Spot {symbol} {field} '{raw}' must be positive"
        )));
    }
    Ok(value.normalize())
}

pub(super) fn finite_positive_f64_to_decimal(field: &str, value: f64) -> HftResult<Decimal> {
    if !value.is_finite() || value <= 0.0 {
        return Err(HftError::Config(format!(
            "startup precision field '{field}' must be finite and positive, got {value}"
        )));
    }
    let rendered = value.to_string();
    let parsed = Decimal::from_str(&rendered)
        .or_else(|_| Decimal::from_scientific(&rendered))
        .map_err(|error| {
            HftError::Config(format!(
                "startup precision field '{field}' ({rendered}) failed exact Decimal parse: {error}"
            ))
        })?;
    if parsed <= Decimal::ZERO {
        return Err(HftError::Config(format!(
            "startup precision field '{field}' must be positive, got {parsed}"
        )));
    }
    Ok(parsed.normalize())
}

/// Verifies exact `CanonicalDepthBook` (`TickPrice` / `LotQty`) compatibility with zero
/// sub-`$1e-6` silent truncation.
pub fn validate_precision_for_canonical_book(
    venue: VenueId,
    symbol: &Symbol,
    precision: &InstrumentPrecision,
) -> HftResult<()> {
    precision.validate().map_err(|error| {
        HftError::Config(format!(
            "startup precision {venue}:{symbol} failed validation: {error}"
        ))
    })?;
    let tick_step = precision.tick_size.exact();
    let lot_step = precision.lot_size.exact();
    if tick_step <= Decimal::ZERO || lot_step <= Decimal::ZERO {
        return Err(HftError::Config(format!(
            "startup precision {venue}:{symbol} requires positive tick_size and lot_size"
        )));
    }
    let one_tick = precision
        .quantize_price(tick_step, RoundingMode::Exact)
        .map_err(|error| {
            HftError::Config(format!(
                "startup precision {venue}:{symbol} failed exact TickPrice round-trip: {error}"
            ))
        })?;
    let tick_back = precision.price_to_decimal(one_tick).map_err(|error| {
        HftError::Config(format!(
            "startup precision {venue}:{symbol} failed TickPrice->Decimal round-trip: {error}"
        ))
    })?;
    if one_tick != TickPrice::from_ticks(1) || tick_back != tick_step {
        return Err(HftError::Config(format!(
            "startup precision {venue}:{symbol} lost tick precision on TickPrice round-trip"
        )));
    }
    let one_lot = precision
        .quantize_qty(lot_step, RoundingMode::Exact)
        .map_err(|error| {
            HftError::Config(format!(
                "startup precision {venue}:{symbol} failed exact LotQty round-trip: {error}"
            ))
        })?;
    let lot_back = precision.qty_to_decimal(one_lot).map_err(|error| {
        HftError::Config(format!(
            "startup precision {venue}:{symbol} failed LotQty->Decimal round-trip: {error}"
        ))
    })?;
    if one_lot != LotQty::from_lots(1) || lot_back != lot_step {
        return Err(HftError::Config(format!(
            "startup precision {venue}:{symbol} lost lot precision on LotQty round-trip"
        )));
    }
    Ok(())
}

pub(super) struct LabeledPrecision<'a> {
    pub(super) label: &'a str,
    pub(super) precision: &'a InstrumentPrecision,
}

pub(super) fn verify_precision_match(
    venue: VenueId,
    symbol: &Symbol,
    lhs: LabeledPrecision<'_>,
    rhs: LabeledPrecision<'_>,
    check_min_qty: bool,
    check_min_notional: bool,
) -> HftResult<()> {
    if lhs.precision.tick_size.exact() != rhs.precision.tick_size.exact() {
        return Err(HftError::Config(format!(
            "startup precision mismatch for {venue}:{symbol}: {} tick_size {} != {} tick_size {}",
            lhs.label,
            lhs.precision.tick_size.exact(),
            rhs.label,
            rhs.precision.tick_size.exact()
        )));
    }
    if lhs.precision.lot_size.exact() != rhs.precision.lot_size.exact() {
        return Err(HftError::Config(format!(
            "startup precision mismatch for {venue}:{symbol}: {} lot_size {} != {} lot_size {}",
            lhs.label,
            lhs.precision.lot_size.exact(),
            rhs.label,
            rhs.precision.lot_size.exact()
        )));
    }
    if check_min_qty && lhs.precision.min_order_lots != rhs.precision.min_order_lots {
        return Err(HftError::Config(format!(
            "startup precision mismatch for {venue}:{symbol}: {} min_order_lots {} != {} min_order_lots {}",
            lhs.label,
            lhs.precision.min_order_lots,
            rhs.label,
            rhs.precision.min_order_lots
        )));
    }
    if check_min_notional && lhs.precision.min_notional_quote != rhs.precision.min_notional_quote {
        return Err(HftError::Config(format!(
            "startup precision mismatch for {venue}:{symbol}: {} min_notional {} != {} min_notional {}",
            lhs.label,
            lhs.precision.min_notional_quote,
            rhs.label,
            rhs.precision.min_notional_quote
        )));
    }
    Ok(())
}

pub(super) fn find_venue_rest_url(venues: &[VenueConfig], target: VenueId) -> Option<&str> {
    venues.iter().find_map(|venue| {
        let exec_venue = venue_config_to_execution_venue_id(venue).ok();
        let market_venue = venue_config_to_market_venue_id(venue).ok();
        if exec_venue == Some(target) || market_venue == Some(target) {
            venue.rest.as_deref()
        } else {
            None
        }
    })
}

pub(super) fn catalog_precision_for<'a>(
    catalog: &'a InstrumentCatalog,
    venue: VenueId,
    symbol: &Symbol,
) -> HftResult<Option<(InstrumentPrecision, &'a InstrumentMeta)>> {
    let id = InstrumentId::new(format!("{}@{}", symbol.as_str(), venue.as_str()));
    match catalog.instrument(&id) {
        Ok(meta) => {
            let prec = meta.precision().map_err(|error| {
                HftError::Config(format!(
                    "startup catalog InstrumentMeta {venue}:{symbol} invalid precision: {error}"
                ))
            })?;
            Ok(Some((prec, meta)))
        }
        Err(_) => Ok(None),
    }
}

pub(super) fn build_ledger_instrument(
    venue: VenueId,
    symbol: &Symbol,
    catalog_meta: Option<&InstrumentMeta>,
    precision: InstrumentPrecision,
) -> LedgerInstrument {
    let (asset_class, product_type) = match catalog_meta {
        Some(meta) => (meta.asset_class, meta.product_type),
        None => match venue {
            VenueId::POLYMARKET | VenueId::BINANCE_PREDICTION => {
                (AssetClass::PredictionMarket, ProductType::PredictionMarket)
            }
            VenueId::BYBIT_LINEAR | VenueId::BINANCE_FUTURES => {
                (AssetClass::Crypto, ProductType::Perp)
            }
            VenueId::BINANCE_TOKENIZED_SECURITIES => (
                AssetClass::TokenizedSecurity,
                ProductType::TokenizedSecuritySpot,
            ),
            _ => (AssetClass::Crypto, ProductType::Spot),
        },
    };
    LedgerInstrument {
        symbol: symbol.clone(),
        venue_symbol: symbol.as_str().to_string(),
        venue,
        asset_class,
        product_type,
        precision: Some(precision),
    }
}
