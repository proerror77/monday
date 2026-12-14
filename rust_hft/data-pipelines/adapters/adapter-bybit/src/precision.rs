//! Bybit v5 linear perpetual instrument precision parser (`/v5/market/instruments-info?category=linear`).

use hft_core::{
    HftError, HftResult, InstrumentPrecision, LotQty, LotSize, RoundingMode, Symbol, TickSize,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashMap;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
struct BybitInstrumentsInfoResponse {
    #[serde(rename = "retCode")]
    ret_code: i32,
    #[serde(rename = "retMsg")]
    ret_msg: String,
    #[serde(default)]
    result: Option<BybitInstrumentsInfoResult>,
}

#[derive(Debug, Deserialize)]
struct BybitInstrumentsInfoResult {
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    list: Option<Vec<BybitInstrumentEntry>>,
    #[serde(rename = "nextPageCursor", default)]
    next_page_cursor: Option<String>,
}

/// One parsed page of Bybit v5 `/v5/market/instruments-info?category=linear`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitLinearInstrumentsPage {
    pub precisions: Vec<(Symbol, InstrumentPrecision)>,
    pub next_page_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BybitInstrumentEntry {
    symbol: String,
    #[serde(rename = "contractType", default)]
    contract_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "priceFilter", default)]
    price_filter: Option<BybitPriceFilter>,
    #[serde(rename = "lotSizeFilter", default)]
    lot_size_filter: Option<BybitLotSizeFilter>,
}

#[derive(Debug, Deserialize)]
struct BybitPriceFilter {
    #[serde(rename = "tickSize", default)]
    tick_size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BybitLotSizeFilter {
    #[serde(rename = "qtyStep", default)]
    qty_step: Option<String>,
    #[serde(rename = "minOrderQty", default)]
    min_order_qty: Option<String>,
    #[serde(rename = "maxOrderQty", default)]
    max_order_qty: Option<String>,
    #[serde(rename = "minNotionalValue", default)]
    min_notional_value: Option<String>,
}

fn parse_positive_decimal(symbol: &str, field: &str, raw: Option<&str>) -> HftResult<Decimal> {
    let raw = raw.ok_or_else(|| {
        HftError::Parse(format!(
            "Bybit linear instruments-info missing {field} for {symbol}"
        ))
    })?;
    if raw.is_empty() || raw.trim() != raw {
        return Err(HftError::Parse(format!(
            "Bybit linear instruments-info {field} '{raw}' for {symbol} is empty or has whitespace"
        )));
    }
    let value = Decimal::from_str(raw).map_err(|error| {
        HftError::Parse(format!(
            "Bybit linear instruments-info {field} '{raw}' for {symbol}: {error}"
        ))
    })?;
    if value <= Decimal::ZERO {
        return Err(HftError::Parse(format!(
            "Bybit linear instruments-info {field} '{raw}' for {symbol} must be positive"
        )));
    }
    Ok(value.normalize())
}

/// Parses one page of Bybit v5 `/v5/market/instruments-info?category=linear` JSON,
/// extracting canonical `InstrumentPrecision` pairs for whichever requested `symbols` appear
/// on this page along with the trimmed `result.nextPageCursor` (if non-empty).
///
/// Rejects non-zero `retCode`, malformed payloads, non-trading contracts, and malformed
/// precision fields fail-closed with zero `f64` parsing. Missing symbols are omitted so callers
/// can continue following `nextPageCursor` across subsequent pages.
pub fn parse_linear_instruments_info_page(
    body: &str,
    symbols: &[Symbol],
) -> HftResult<BybitLinearInstrumentsPage> {
    let response: BybitInstrumentsInfoResponse = serde_json::from_str(body).map_err(|error| {
        HftError::Serialization(format!("Bybit REST instruments-info parse: {error}"))
    })?;
    if response.ret_code != 0 {
        return Err(HftError::Network(format!(
            "Bybit REST instruments-info error {}: {}",
            response.ret_code, response.ret_msg
        )));
    }
    let result = response.result.ok_or_else(|| {
        HftError::Parse("Bybit linear instruments-info response missing result object".to_string())
    })?;
    if let Some(category) = result.category.as_deref() {
        if !category.eq_ignore_ascii_case("linear") {
            return Err(HftError::Parse(format!(
                "Bybit instruments-info has category '{category}', expected linear"
            )));
        }
    }
    let entries = result.list.ok_or_else(|| {
        HftError::Parse("Bybit linear instruments-info response missing result.list".to_string())
    })?;
    let next_page_cursor = result
        .next_page_cursor
        .map(|cursor| cursor.trim().to_string())
        .filter(|cursor| !cursor.is_empty());

    let mut by_symbol: HashMap<&str, &BybitInstrumentEntry> = HashMap::with_capacity(entries.len());
    for entry in &entries {
        by_symbol.insert(entry.symbol.as_str(), entry);
    }

    let mut out = Vec::new();
    for symbol in symbols {
        let sym = symbol.as_str();
        let Some(entry) = by_symbol.get(sym).copied() else {
            continue;
        };
        if let Some(contract_type) = entry.contract_type.as_deref() {
            if contract_type != "LinearPerpetual" {
                return Err(HftError::Parse(format!(
                    "Bybit linear symbol {sym} has contractType '{contract_type}', expected LinearPerpetual"
                )));
            }
        }
        if let Some(status) = entry.status.as_deref() {
            if status != "Trading" {
                return Err(HftError::Parse(format!(
                    "Bybit linear symbol {sym} has status '{status}', expected Trading"
                )));
            }
        }

        let price_filter = entry.price_filter.as_ref().ok_or_else(|| {
            HftError::Parse(format!(
                "Bybit linear instruments-info entry for {sym} missing priceFilter"
            ))
        })?;
        let lot_filter = entry.lot_size_filter.as_ref().ok_or_else(|| {
            HftError::Parse(format!(
                "Bybit linear instruments-info entry for {sym} missing lotSizeFilter"
            ))
        })?;

        let tick_dec = parse_positive_decimal(
            sym,
            "priceFilter.tickSize",
            price_filter.tick_size.as_deref(),
        )?;
        let qty_step_dec =
            parse_positive_decimal(sym, "lotSizeFilter.qtyStep", lot_filter.qty_step.as_deref())?;
        let min_order_qty_dec = parse_positive_decimal(
            sym,
            "lotSizeFilter.minOrderQty",
            lot_filter.min_order_qty.as_deref(),
        )?;
        let min_notional_dec = parse_positive_decimal(
            sym,
            "lotSizeFilter.minNotionalValue",
            lot_filter.min_notional_value.as_deref(),
        )?;

        let tick_size = TickSize::from_decimal(tick_dec).map_err(|error| {
            HftError::Parse(format!("Bybit linear {sym} invalid tickSize: {error}"))
        })?;
        let lot_size = LotSize::from_decimal(qty_step_dec).map_err(|error| {
            HftError::Parse(format!("Bybit linear {sym} invalid qtyStep: {error}"))
        })?;
        let min_order_lots = lot_size
            .quantize_steps(min_order_qty_dec, RoundingMode::Ceil)
            .map(LotQty::from_lots)
            .map_err(|error| {
                HftError::Parse(format!("Bybit linear {sym} invalid minOrderQty: {error}"))
            })?;

        let max_order_lots = match lot_filter.max_order_qty.as_deref() {
            Some(raw) => {
                let max_qty_dec =
                    parse_positive_decimal(sym, "lotSizeFilter.maxOrderQty", Some(raw))?;
                let lots = lot_size
                    .quantize_steps(max_qty_dec, RoundingMode::Floor)
                    .map(LotQty::from_lots)
                    .map_err(|error| {
                        HftError::Parse(format!("Bybit linear {sym} invalid maxOrderQty: {error}"))
                    })?;
                Some(lots)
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
        .map_err(|error| {
            HftError::Parse(format!(
                "Bybit linear {sym} failed InstrumentPrecision validation: {error}"
            ))
        })?;
        out.push((symbol.clone(), precision));
    }

    Ok(BybitLinearInstrumentsPage {
        precisions: out,
        next_page_cursor,
    })
}

/// Parses a single-page Bybit v5 `/v5/market/instruments-info?category=linear` JSON response into
/// canonical `hft_core::InstrumentPrecision` pairs in the exact order of `symbols`, failing
/// closed if any requested symbol is absent.
pub fn parse_linear_instruments_info_precisions(
    body: &str,
    symbols: &[Symbol],
) -> HftResult<Vec<(Symbol, InstrumentPrecision)>> {
    let page = parse_linear_instruments_info_page(body, symbols)?;
    if page.precisions.len() != symbols.len() {
        let found: HashMap<&str, ()> = page
            .precisions
            .iter()
            .map(|(sym, _)| (sym.as_str(), ()))
            .collect();
        for symbol in symbols {
            if !found.contains_key(symbol.as_str()) {
                return Err(HftError::Parse(format!(
                    "Bybit linear instruments-info does not list required symbol {}",
                    symbol.as_str()
                )));
            }
        }
    }
    Ok(page.precisions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{PrecisionError, TickPrice};

    const LINEAR_INSTRUMENTS_FIXTURE: &str = r#"{
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "category": "linear",
            "list": [
                {
                    "symbol": "BTCUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "baseCoin": "BTC",
                    "quoteCoin": "USDT",
                    "priceFilter": {
                        "minPrice": "0.10",
                        "maxPrice": "1999999.80",
                        "tickSize": "0.10"
                    },
                    "lotSizeFilter": {
                        "maxOrderQty": "1190.000",
                        "minOrderQty": "0.001",
                        "qtyStep": "0.001",
                        "minNotionalValue": "5"
                    }
                },
                {
                    "symbol": "1000PEPEUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "baseCoin": "1000PEPE",
                    "quoteCoin": "USDT",
                    "priceFilter": {
                        "minPrice": "0.0000001",
                        "maxPrice": "1.9999998",
                        "tickSize": "0.0000001"
                    },
                    "lotSizeFilter": {
                        "maxOrderQty": "1000000000",
                        "minOrderQty": "100",
                        "qtyStep": "100",
                        "minNotionalValue": "5"
                    }
                },
                {
                    "symbol": "XRPUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "baseCoin": "XRP",
                    "quoteCoin": "USDT",
                    "priceFilter": {
                        "tickSize": "0.0001"
                    },
                    "lotSizeFilter": {
                        "minOrderQty": "0.1",
                        "qtyStep": "0.1",
                        "minNotionalValue": "5"
                    }
                },
                {
                    "symbol": "SOLUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "baseCoin": "SOL",
                    "quoteCoin": "USDT",
                    "priceFilter": {
                        "tickSize": "0.01"
                    },
                    "lotSizeFilter": {
                        "minOrderQty": "0.1",
                        "qtyStep": "0.1",
                        "minNotionalValue": "5.5"
                    }
                },
                {
                    "symbol": "CLOSEDUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Closed",
                    "priceFilter": {
                        "tickSize": "0.01"
                    },
                    "lotSizeFilter": {
                        "minOrderQty": "1",
                        "qtyStep": "1",
                        "minNotionalValue": "5"
                    }
                }
            ],
            "nextPageCursor": ""
        }
    }"#;

    #[test]
    fn parses_realistic_linear_instruments_in_requested_order_with_exact_precision() {
        let requested = [
            Symbol::new("SOLUSDT"),
            Symbol::new("1000PEPEUSDT"),
            Symbol::new("BTCUSDT"),
            Symbol::new("XRPUSDT"),
        ];
        let parsed =
            parse_linear_instruments_info_precisions(LINEAR_INSTRUMENTS_FIXTURE, &requested)
                .expect("valid Bybit v5 linear instruments-info");
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].0, Symbol::new("SOLUSDT"));
        assert_eq!(parsed[1].0, Symbol::new("1000PEPEUSDT"));
        assert_eq!(parsed[2].0, Symbol::new("BTCUSDT"));
        assert_eq!(parsed[3].0, Symbol::new("XRPUSDT"));

        // SOLUSDT
        let sol = &parsed[0].1;
        assert_eq!(sol.tick_size.exact(), Decimal::new(1, 2));
        assert_eq!(sol.lot_size.exact(), Decimal::new(1, 1));
        assert_eq!(sol.min_order_lots, LotQty::from_lots(1));
        assert_eq!(sol.max_order_lots, None);
        assert_eq!(sol.min_notional_quote, Decimal::new(55, 1));
        assert_eq!(sol.price_bounds, None);

        // 1000PEPEUSDT (7-decimal altcoin tick that legacy scale-6 fixed point could not hold)
        let pepe = &parsed[1].1;
        assert_eq!(pepe.tick_size.scale(), 7);
        assert_eq!(pepe.tick_size.exact(), Decimal::new(1, 7));
        assert_eq!(pepe.lot_size.exact(), Decimal::from(100));
        assert_eq!(pepe.min_order_lots, LotQty::from_lots(1));
        assert_eq!(pepe.max_order_lots, Some(LotQty::from_lots(10_000_000)));
        let pepe_price = pepe
            .parse_price_str("0.0000123", RoundingMode::Exact)
            .expect("on-tick 1000PEPEUSDT price");
        assert_eq!(pepe_price, TickPrice::from_ticks(123));
        assert_eq!(
            pepe.price_to_decimal(pepe_price).unwrap(),
            Decimal::from_str("0.0000123").unwrap()
        );
        assert!(matches!(
            pepe.parse_price_str("0.00001235", RoundingMode::Exact),
            Err(PrecisionError::NotOnStep { .. })
        ));

        // BTCUSDT
        let btc = &parsed[2].1;
        assert_eq!(btc.tick_size.exact(), Decimal::new(1, 1));
        assert_eq!(btc.lot_size.exact(), Decimal::new(1, 3));
        assert_eq!(btc.min_order_lots, LotQty::from_lots(1));
        assert_eq!(btc.max_order_lots, Some(LotQty::from_lots(1_190_000)));
        assert_eq!(btc.min_notional_quote, Decimal::from(5));

        // XRPUSDT
        let xrp = &parsed[3].1;
        assert_eq!(xrp.tick_size.exact(), Decimal::new(1, 4));
        assert_eq!(xrp.lot_size.exact(), Decimal::new(1, 1));
        assert_eq!(xrp.min_order_lots, LotQty::from_lots(1));
        assert_eq!(xrp.min_notional_quote, Decimal::from(5));
    }

    #[test]
    fn rejects_non_zero_ret_code_malformed_json_wrong_category_and_missing_or_closed_symbols() {
        let err_ret_code =
            r#"{"retCode": 10001, "retMsg": "Invalid category", "result": {"list": []}}"#;
        assert!(matches!(
            parse_linear_instruments_info_precisions(err_ret_code, &[Symbol::new("BTCUSDT")]),
            Err(HftError::Network(msg)) if msg.contains("10001")
        ));

        assert!(matches!(
            parse_linear_instruments_info_precisions("{not-json", &[Symbol::new("BTCUSDT")]),
            Err(HftError::Serialization(_))
        ));

        let wrong_category =
            r#"{"retCode": 0, "retMsg": "OK", "result": {"category": "spot", "list": []}}"#;
        assert!(matches!(
            parse_linear_instruments_info_precisions(wrong_category, &[]),
            Err(HftError::Parse(msg)) if msg.contains("expected linear")
        ));

        assert!(matches!(
            parse_linear_instruments_info_precisions(
                LINEAR_INSTRUMENTS_FIXTURE,
                &[Symbol::new("MISSINGUSDT")]
            ),
            Err(HftError::Parse(msg)) if msg.contains("MISSINGUSDT")
        ));

        assert!(matches!(
            parse_linear_instruments_info_precisions(
                LINEAR_INSTRUMENTS_FIXTURE,
                &[Symbol::new("CLOSEDUSDT")]
            ),
            Err(HftError::Parse(msg)) if msg.contains("Closed")
        ));
    }

    #[test]
    fn rejects_missing_non_positive_and_malformed_precision_fields_fail_closed() {
        let bad_payloads = [
            // Zero tickSize
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0"},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"0.001","minNotionalValue":"5"}}]}}"#,
            // Negative qtyStep
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0.1"},"lotSizeFilter":{"qtyStep":"-0.001","minOrderQty":"0.001","minNotionalValue":"5"}}]}}"#,
            // Non-numeric minOrderQty
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0.1"},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"abc","minNotionalValue":"5"}}]}}"#,
            // Missing minNotionalValue
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0.1"},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"0.001"}}]}}"#,
            // Zero minNotionalValue
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0.1"},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"0.001","minNotionalValue":"0"}}]}}"#,
            // Missing priceFilter
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"0.001","minNotionalValue":"5"}}]}}"#,
            // maxOrderQty below minOrderQty
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":"0.1"},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"1.000","maxOrderQty":"0.500","minNotionalValue":"5"}}]}}"#,
            // Whitespace-padded tickSize
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","status":"Trading","priceFilter":{"tickSize":" 0.1 "},"lotSizeFilter":{"qtyStep":"0.001","minOrderQty":"0.001","minNotionalValue":"5"}}]}}"#,
        ];
        for (idx, body) in bad_payloads.iter().enumerate() {
            let result = parse_linear_instruments_info_precisions(body, &[Symbol::new("BTCUSDT")]);
            assert!(
                matches!(result, Err(HftError::Parse(_))),
                "bad fixture #{idx} should fail with HftError::Parse, got {result:?}"
            );
        }
    }
}
