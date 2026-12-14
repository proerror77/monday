//! Live REST exchange-info precision fetcher (with Bybit `nextPageCursor` pagination)
//! and atomic cross-venue `AccountLedger` precision registration helpers.

#![forbid(unsafe_code)]

use super::startup_precision_provider::{
    parse_binance_spot_exchange_info_precisions, StartupPrecisionProvider,
};
use account_ledger::LedgerInstrument;
use async_trait::async_trait;
use engine::Engine;
use hft_core::{HftError, HftResult, InstrumentPrecision, Symbol, VenueId};
use std::collections::BTreeMap;

#[cfg(feature = "adapter-bybit-data")]
const DEFAULT_BYBIT_REST_URL: &str = "https://api.bybit.com";
#[cfg(feature = "adapter-bybit-data")]
const MAX_BYBIT_INSTRUMENTS_PAGES: usize = 20;
const DEFAULT_BINANCE_SPOT_REST_URL: &str = "https://api.binance.com";
const DEFAULT_REST_TIMEOUT_MS: u64 = 10_000;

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

#[cfg(feature = "adapter-bybit-data")]
fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(feature = "adapter-bybit-data")]
async fn fetch_bybit_linear_precisions(
    rest_base_url: Option<&str>,
    symbols: &[Symbol],
) -> HftResult<Vec<(Symbol, InstrumentPrecision)>> {
    use std::collections::{HashMap, HashSet};

    let base_url = rest_base_url
        .unwrap_or(DEFAULT_BYBIT_REST_URL)
        .trim_end_matches('/')
        .to_string();
    let client = integration::http::HttpClient::new(integration::http::HttpClientConfig {
        base_url,
        timeout_ms: DEFAULT_REST_TIMEOUT_MS,
        user_agent: "monday-startup-metadata-gate/1.0".to_string(),
    })
    .map_err(|error| HftError::Network(format!("Bybit startup precision HTTP init: {error}")))?;

    let mut resolved: HashMap<Symbol, InstrumentPrecision> = HashMap::with_capacity(symbols.len());
    let mut remaining: Vec<Symbol> = symbols.to_vec();
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut cursor: Option<String> = None;

    for _page_idx in 0..MAX_BYBIT_INSTRUMENTS_PAGES {
        let path = match cursor.as_deref() {
            Some(c) => format!(
                "/v5/market/instruments-info?category=linear&limit=1000&cursor={}",
                encode_query_component(c)
            ),
            None => "/v5/market/instruments-info?category=linear&limit=1000".to_string(),
        };
        let response = client.get(&path, None).await.map_err(|error| {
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
        let page = adapter_bybit_data::parse_linear_instruments_info_page(&body, &remaining)?;
        for (sym, prec) in page.precisions {
            resolved.entry(sym).or_insert(prec);
        }
        remaining.retain(|sym| !resolved.contains_key(sym));
        if remaining.is_empty() {
            break;
        }
        match page.next_page_cursor {
            None => {
                let missing: Vec<&str> = remaining.iter().map(Symbol::as_str).collect();
                return Err(HftError::Parse(format!(
                    "Bybit linear instruments-info does not list required symbol(s): {}",
                    missing.join(", ")
                )));
            }
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(HftError::Network(format!(
                        "Bybit linear instruments-info pagination repeated cursor '{next}' without progress"
                    )));
                }
                cursor = Some(next);
            }
        }
    }

    if !remaining.is_empty() {
        let missing: Vec<&str> = remaining.iter().map(Symbol::as_str).collect();
        return Err(HftError::Network(format!(
            "Bybit linear instruments-info exceeded {MAX_BYBIT_INSTRUMENTS_PAGES} pages with unresolved symbol(s): {}",
            missing.join(", ")
        )));
    }

    symbols
        .iter()
        .map(|sym| {
            let prec = resolved.get(sym).cloned().ok_or_else(|| {
                HftError::Parse(format!(
                    "Bybit linear instruments-info missing resolved symbol {}",
                    sym.as_str()
                ))
            })?;
            Ok((sym.clone(), prec))
        })
        .collect()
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
            VenueId::BYBIT_LINEAR => fetch_bybit_linear_precisions(rest_base_url, symbols).await,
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

/// Validates and atomically registers startup precisions into `Engine` (`AggregationEngine` +
/// symbol-keyed `AccountLedger`), failing closed before any mutation if two venues declare
/// conflicting `InstrumentPrecision` for the same symbol or conflict with an already-registered
/// `AccountLedger` entry.
pub(super) fn register_startup_precisions_atomic(
    engine: &mut Engine,
    to_register: Vec<(LedgerInstrument, InstrumentPrecision)>,
) -> HftResult<()> {
    let mut seen_by_symbol: BTreeMap<&str, (VenueId, &InstrumentPrecision)> = BTreeMap::new();
    for (ledger_inst, precision) in &to_register {
        if let Some((prev_venue, prev_prec)) = seen_by_symbol.get(ledger_inst.symbol.as_str()) {
            if *prev_prec != precision {
                return Err(HftError::Config(format!(
                    "startup metadata gate conflicting cross-venue AccountLedger precision for symbol {}: {} (tick={}, lot={}) vs {} (tick={}, lot={})",
                    ledger_inst.symbol,
                    prev_venue,
                    prev_prec.tick_size.exact(),
                    prev_prec.lot_size.exact(),
                    ledger_inst.venue,
                    precision.tick_size.exact(),
                    precision.lot_size.exact()
                )));
            }
        } else {
            seen_by_symbol.insert(ledger_inst.symbol.as_str(), (ledger_inst.venue, precision));
        }
        if let Some(existing) = engine.ledger_instrument(&ledger_inst.symbol) {
            if let Some(existing_prec) = existing.precision.as_ref() {
                if existing_prec != precision {
                    return Err(HftError::Config(format!(
                        "startup metadata gate conflicting existing AccountLedger precision for symbol {} (existing venue {}: {:?} vs incoming venue {}: {:?})",
                        ledger_inst.symbol, existing.venue, existing_prec, ledger_inst.venue, precision
                    )));
                }
            }
        }
    }
    for (ledger_inst, precision) in to_register {
        engine.register_startup_instrument_precision(ledger_inst, precision)?;
    }
    Ok(())
}
