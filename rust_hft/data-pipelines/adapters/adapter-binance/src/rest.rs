//! Binance REST API 客戶端

use crate::converter::MessageConverter;
use crate::message_types::*;
pub use adapters_common::kline_warmup::{
    filter_dedup_kline_bar, merge_and_dedup_warmup_bars, plan_rest_kline_pagination_end_ms,
    plan_tail_catchup_bars, MINUTE_MS,
};
use hft_core::{
    now_micros, ExchangeEventTimestamp, HftError, HftResult, InstrumentPrecision, LotQty, LotSize,
    MarketDataTimestamps, PrecisionError, Price, Quantity, RoundingMode, Symbol, TickSize, VenueId,
};
use ports::AggregatedBar;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::{debug, info};

pub const REST_BASE_URL: &str = "https://api.binance.com";
pub const REST_USDM_BASE_URL: &str = "https://fapi.binance.com";
pub const BINANCE_USDM_REST_KLINE_MAX_LIMIT: usize = 1500;
pub const BINANCE_SPOT_REST_KLINE_MAX_LIMIT: usize = 1000;
const BINANCE_WARMUP_CONCURRENCY: usize = 6;

fn classify_http_error(status: u16, retry_after: Option<&str>, body: &str) -> HftError {
    let retry = retry_after
        .filter(|value| !value.is_empty())
        .map(|value| format!("; retry-after={value}s"))
        .unwrap_or_default();
    let message = format!("Binance public REST {status}{retry}: {body}");
    match status {
        418 | 429 => HftError::RateLimit(message),
        400..=499 => HftError::Exchange(message),
        _ => HftError::Network(message),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceSymbolPrecision {
    pub symbol: String,
    pub tick_size: Decimal,
    pub qty_step: Decimal,
    pub min_order_qty: Decimal,
    pub min_notional_value: Decimal,
}

impl BinanceSymbolPrecision {
    /// Converts parsed Binance `/fapi/v1/exchangeInfo` decimal precision filters into
    /// canonical `hft_core::InstrumentPrecision` without any floating-point conversion.
    pub fn to_instrument_precision(&self) -> Result<InstrumentPrecision, PrecisionError> {
        let tick_size = TickSize::from_decimal(self.tick_size)?;
        let lot_size = LotSize::from_decimal(self.qty_step)?;
        if self.min_order_qty <= Decimal::ZERO {
            return Err(PrecisionError::InvalidMinOrderQty(self.min_order_qty));
        }
        let min_order_lots =
            LotQty::from_lots(lot_size.quantize_steps(self.min_order_qty, RoundingMode::Ceil)?);
        InstrumentPrecision::new(
            tick_size,
            lot_size,
            min_order_lots,
            None,
            self.min_notional_value,
            None,
        )
    }
}

fn parse_u64_json_cell(cell: &serde_json::Value, field: &str) -> HftResult<u64> {
    if let Some(value) = cell.as_u64() {
        return Ok(value);
    }
    if let Some(text) = cell.as_str() {
        return text.parse::<u64>().map_err(|error| {
            HftError::Parse(format!("Binance REST kline {field} '{text}': {error}"))
        });
    }
    Err(HftError::Parse(format!(
        "Binance REST kline {field} must be an integer or string"
    )))
}

fn parse_str_json_cell<'a>(cell: &'a serde_json::Value, field: &str) -> HftResult<&'a str> {
    cell.as_str()
        .ok_or_else(|| HftError::Parse(format!("Binance REST kline {field} must be a string")))
}

/// Parse one `/fapi/v1/klines` or `/api/v3/klines` 1m kline array page into canonical
/// `AggregatedBar` values, excluding any unclosed bar (`close_time >= now_ms` or
/// `open_time >= current_minute_open_ms`).
pub fn parse_rest_kline_page(
    symbol: &Symbol,
    venue_id: VenueId,
    body: &str,
    now_ms: u64,
) -> HftResult<Vec<AggregatedBar>> {
    let rows: Vec<Vec<serde_json::Value>> = serde_json::from_str(body)
        .map_err(|error| HftError::Serialization(format!("Binance REST kline parse: {error}")))?;
    let current_minute_open_ms = (now_ms / MINUTE_MS) * MINUTE_MS;
    let mut bars = Vec::with_capacity(rows.len());

    for row in rows {
        if row.len() < 8 {
            return Err(HftError::Parse(format!(
                "Binance REST kline row for {} has {} columns, expected at least 8",
                symbol.as_str(),
                row.len()
            )));
        }
        let open_time_ms = parse_u64_json_cell(&row[0], "open_time")?;
        let raw_close_time_ms = parse_u64_json_cell(&row[6], "close_time")?;
        // Exclude the currently open unclosed bar via both close_time and minute boundary.
        if raw_close_time_ms >= now_ms || open_time_ms >= current_minute_open_ms {
            continue;
        }
        let open = Price(
            Decimal::from_str(parse_str_json_cell(&row[1], "open")?)
                .map_err(|error| HftError::Parse(format!("Binance REST kline open: {error}")))?,
        );
        let high = Price(
            Decimal::from_str(parse_str_json_cell(&row[2], "high")?)
                .map_err(|error| HftError::Parse(format!("Binance REST kline high: {error}")))?,
        );
        let low = Price(
            Decimal::from_str(parse_str_json_cell(&row[3], "low")?)
                .map_err(|error| HftError::Parse(format!("Binance REST kline low: {error}")))?,
        );
        let close = Price(
            Decimal::from_str(parse_str_json_cell(&row[4], "close")?)
                .map_err(|error| HftError::Parse(format!("Binance REST kline close: {error}")))?,
        );
        let volume = Quantity(MessageConverter::parse_non_negative_decimal(
            "REST kline volume",
            parse_str_json_cell(&row[5], "volume")?,
        )?);
        let quote_volume = MessageConverter::parse_non_negative_decimal(
            "REST kline quote_volume",
            parse_str_json_cell(&row[7], "quote_volume")?,
        )?;
        let trade_count = row
            .get(8)
            .and_then(serde_json::Value::as_u64)
            .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX));
        let open_time_us = open_time_ms
            .checked_mul(1_000)
            .ok_or_else(|| HftError::Parse("Binance REST kline open_time overflow".to_string()))?;
        let close_time_us = open_time_ms
            .checked_add(MINUTE_MS)
            .and_then(|ms| ms.checked_mul(1_000))
            .ok_or_else(|| HftError::Parse("Binance REST kline close_time overflow".to_string()))?;

        bars.push(AggregatedBar {
            symbol: symbol.clone(),
            interval_ms: MINUTE_MS,
            open_time: open_time_us,
            close_time: close_time_us,
            open,
            high,
            low,
            close,
            volume,
            quote_volume: Some(quote_volume),
            trade_count,
            source_venue: Some(venue_id),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(close_time_us)),
                exchange_trade: None,
                exchange_publish: None,
                local_receive: None,
            },
        });
    }

    Ok(bars)
}

fn parse_positive_filter_decimal(
    filters: &[serde_json::Value],
    filter_type: &str,
    field: &str,
    symbol: &str,
) -> HftResult<Decimal> {
    let filter = filters
        .iter()
        .find(|entry| {
            entry.get("filterType").and_then(serde_json::Value::as_str) == Some(filter_type)
        })
        .ok_or_else(|| {
            HftError::Parse(format!(
                "Binance USD-M exchangeInfo for {symbol} is missing {filter_type}"
            ))
        })?;
    let raw = filter
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            HftError::Parse(format!(
                "Binance USD-M exchangeInfo {filter_type}.{field} for {symbol} is missing"
            ))
        })?;
    let value = Decimal::from_str(raw).map_err(|error| {
        HftError::Parse(format!(
            "Binance USD-M exchangeInfo {filter_type}.{field} '{raw}' for {symbol}: {error}"
        ))
    })?;
    if value <= Decimal::ZERO {
        return Err(HftError::Parse(format!(
            "Binance USD-M exchangeInfo {filter_type}.{field} for {symbol} must be positive"
        )));
    }
    Ok(value.normalize())
}

/// Parse per-symbol tick, lot, minimum quantity, and minimum notional rules from Binance USD-M
/// `/fapi/v1/exchangeInfo` for the requested perpetual symbols.
pub fn parse_usdm_exchange_info_precisions(
    body: &str,
    symbols: &[Symbol],
) -> HftResult<Vec<BinanceSymbolPrecision>> {
    let payload: serde_json::Value = serde_json::from_str(body).map_err(|error| {
        HftError::Serialization(format!("Binance USD-M exchangeInfo parse: {error}"))
    })?;
    let entries = payload
        .get("symbols")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            HftError::Parse("Binance USD-M exchangeInfo response missing symbols array".to_string())
        })?;

    let mut by_symbol: HashMap<&str, &serde_json::Value> = HashMap::with_capacity(entries.len());
    for entry in entries {
        if let Some(name) = entry.get("symbol").and_then(serde_json::Value::as_str) {
            by_symbol.insert(name, entry);
        }
    }

    let mut out = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        let sym = symbol.as_str();
        let entry = by_symbol.get(sym).copied().ok_or_else(|| {
            HftError::Parse(format!(
                "Binance USD-M exchangeInfo does not list required symbol {sym}"
            ))
        })?;
        let contract_type = entry
            .get("contractType")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if contract_type != "PERPETUAL" {
            return Err(HftError::Parse(format!(
                "Binance USD-M symbol {sym} has contractType '{contract_type}', expected PERPETUAL"
            )));
        }
        let status = entry
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if status != "TRADING" {
            return Err(HftError::Parse(format!(
                "Binance USD-M symbol {sym} has status '{status}', expected TRADING"
            )));
        }
        let filters = entry
            .get("filters")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                HftError::Parse(format!(
                    "Binance USD-M exchangeInfo entry for {sym} missing filters array"
                ))
            })?;
        out.push(BinanceSymbolPrecision {
            symbol: sym.to_string(),
            tick_size: parse_positive_filter_decimal(filters, "PRICE_FILTER", "tickSize", sym)?,
            qty_step: parse_positive_filter_decimal(filters, "LOT_SIZE", "stepSize", sym)?,
            min_order_qty: parse_positive_filter_decimal(filters, "LOT_SIZE", "minQty", sym)?,
            min_notional_value: parse_positive_filter_decimal(
                filters,
                "MIN_NOTIONAL",
                "notional",
                sym,
            )?,
        });
    }

    Ok(out)
}

#[derive(Clone)]
pub struct BinanceRestClient {
    client: integration::http::HttpClient,
    depth_path: &'static str,
    ping_path: &'static str,
    klines_path: &'static str,
    exchange_info_path: &'static str,
    usdm: bool,
}

impl Default for BinanceRestClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BinanceRestClient {
    pub fn new() -> Self {
        Self::with_base_url(REST_BASE_URL.to_string())
    }

    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        let config = integration::http::HttpClientConfig {
            base_url: base_url.into(),
            timeout_ms: 10000,
            user_agent: "HFT-Binance-Adapter/1.0".to_string(),
        };
        let client =
            integration::http::HttpClient::new(config).expect("Failed to create HTTP client");

        Self {
            client,
            depth_path: "/api/v3/depth",
            ping_path: "/api/v3/ping",
            klines_path: "/api/v3/klines",
            exchange_info_path: "/api/v3/exchangeInfo",
            usdm: false,
        }
    }

    pub fn with_usdm(mut self) -> Self {
        if self.client.cfg.base_url == REST_BASE_URL {
            self.client.cfg.base_url = REST_USDM_BASE_URL.to_string();
        }
        self.depth_path = "/fapi/v1/depth";
        self.ping_path = "/fapi/v1/ping";
        self.klines_path = "/fapi/v1/klines";
        self.exchange_info_path = "/fapi/v1/exchangeInfo";
        self.usdm = true;
        self
    }

    #[must_use]
    pub const fn max_kline_limit(&self) -> usize {
        if self.usdm {
            BINANCE_USDM_REST_KLINE_MAX_LIMIT
        } else {
            BINANCE_SPOT_REST_KLINE_MAX_LIMIT
        }
    }

    #[cfg(test)]
    pub(crate) fn endpoint_paths(&self) -> (&'static str, &'static str) {
        (self.depth_path, self.ping_path)
    }

    #[cfg(test)]
    pub(crate) fn klines_path(&self) -> &'static str {
        self.klines_path
    }

    /// 獲取訂單簿快照
    pub async fn get_depth(&self, symbol: &Symbol, limit: Option<u16>) -> HftResult<DepthSnapshot> {
        let limit = limit.unwrap_or(100);
        let symbol_str = symbol.to_string();

        let path = format!("{}?symbol={}&limit={}", self.depth_path, symbol_str, limit);

        debug!("獲取 {} 深度快照，限制: {}", symbol, limit);

        let response = self
            .client
            .get(&path, None)
            .await
            .map_err(|e| HftError::Network(format!("REST API 請求失敗: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response.text().await.unwrap_or_default();

            return Err(classify_http_error(status, retry_after.as_deref(), &body));
        }

        let text = response
            .text()
            .await
            .map_err(|e| HftError::Network(format!("讀取響應失敗: {}", e)))?;

        let snapshot: DepthSnapshot = Self::parse_json(&text)
            .map_err(|e| HftError::Parse(format!("解析深度快照失敗: {}", e)))?;

        info!(
            "獲取 {} 深度快照成功，序號: {}, 買檔: {}, 賣檔: {}",
            symbol,
            snapshot.last_update_id,
            snapshot.bids.len(),
            snapshot.asks.len()
        );

        Ok(snapshot)
    }

    /// Fetch one REST 1m kline page for `symbol` using `/fapi/v1/klines` (USD-M) or `/api/v3/klines` (Spot).
    pub async fn get_kline_1m_page(
        &self,
        symbol: &Symbol,
        limit: usize,
        end_time_ms: Option<u64>,
        now_ms: u64,
        venue_id: VenueId,
    ) -> HftResult<Vec<AggregatedBar>> {
        let clamped_limit = limit.clamp(1, self.max_kline_limit());
        let mut path = format!(
            "{}?symbol={}&interval=1m&limit={}",
            self.klines_path,
            symbol.as_str(),
            clamped_limit
        );
        if let Some(end_ms) = end_time_ms {
            path.push_str(&format!("&endTime={end_ms}"));
        }

        let response = self.client.get(&path, None).await.map_err(|error| {
            HftError::Network(format!(
                "Binance REST kline request failed for {}: {error}",
                symbol.as_str()
            ))
        })?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status, retry_after.as_deref(), &body));
        }

        let body = response.text().await.map_err(|error| {
            HftError::Network(format!(
                "Binance REST kline body read failed for {}: {error}",
                symbol.as_str()
            ))
        })?;
        parse_rest_kline_page(symbol, venue_id, &body, now_ms)
    }

    /// Fetch up to `target_bars` closed 1m warmup bars for one symbol, paginating backward when needed.
    pub async fn fetch_symbol_warmup_bars(
        &self,
        symbol: &Symbol,
        target_bars: usize,
        now_ms: u64,
        venue_id: VenueId,
    ) -> HftResult<Vec<AggregatedBar>> {
        if target_bars == 0 {
            return Ok(Vec::new());
        }
        let max_limit = self.max_kline_limit();
        let current_minute_open_ms = (now_ms / MINUTE_MS) * MINUTE_MS;
        let mut by_open_time: BTreeMap<u64, AggregatedBar> = BTreeMap::new();
        let mut end_ms: Option<u64> = Some(current_minute_open_ms.saturating_sub(1));
        let max_pages = (target_bars / max_limit).saturating_add(3);

        for _ in 0..max_pages {
            if by_open_time.len() >= target_bars {
                break;
            }
            let remaining = target_bars.saturating_sub(by_open_time.len());
            let limit = remaining.min(max_limit);
            let page = self
                .get_kline_1m_page(symbol, limit, end_ms, now_ms, venue_id)
                .await?;
            if page.is_empty() {
                break;
            }
            let earliest_ms = page.iter().map(|bar| bar.open_time / 1_000).min();
            let prev_len = by_open_time.len();
            for bar in page {
                by_open_time.insert(bar.open_time, bar);
            }
            if by_open_time.len() == prev_len {
                break;
            }
            let next_end = plan_rest_kline_pagination_end_ms(earliest_ms);
            if next_end.is_none() || next_end == end_ms {
                break;
            }
            end_ms = next_end;
        }

        Ok(merge_and_dedup_warmup_bars(
            by_open_time.into_values().collect(),
            target_bars,
        ))
    }

    /// Fetch closed 1m warmup bars for all symbols concurrently with bounded concurrency,
    /// returning bars ordered chronologically `(open_time, symbol_order)`.
    pub async fn fetch_all_warmup_bars(
        &self,
        symbols: &[Symbol],
        target_bars: usize,
        venue_id: VenueId,
    ) -> HftResult<Vec<AggregatedBar>> {
        if target_bars == 0 || symbols.is_empty() {
            return Ok(Vec::new());
        }
        let now_ms = now_micros() / 1_000;
        let semaphore = Arc::new(Semaphore::new(BINANCE_WARMUP_CONCURRENCY));
        let mut handles = Vec::with_capacity(symbols.len());

        for (sym_order, symbol) in symbols.iter().cloned().enumerate() {
            let permit_sem = Arc::clone(&semaphore);
            let rest = self.clone();
            handles.push(tokio::spawn(async move {
                let _permit = permit_sem.acquire_owned().await.map_err(|error| {
                    HftError::Network(format!("Binance warmup semaphore closed: {error}"))
                })?;
                let bars = rest
                    .fetch_symbol_warmup_bars(&symbol, target_bars, now_ms, venue_id)
                    .await?;
                Ok::<(usize, Vec<AggregatedBar>), HftError>((sym_order, bars))
            }));
        }

        let mut tagged = Vec::new();
        for handle in handles {
            let (sym_order, bars) = handle.await.map_err(|error| {
                HftError::Network(format!("Binance warmup join error: {error}"))
            })??;
            for bar in bars {
                tagged.push((bar.open_time, sym_order, bar));
            }
        }
        tagged.sort_by_key(|(open_time, sym_order, _)| (*open_time, *sym_order));
        Ok(tagged.into_iter().map(|(_, _, bar)| bar).collect())
    }

    /// Fetch USD-M perpetual symbol precision metadata from `/fapi/v1/exchangeInfo`.
    pub async fn get_usdm_symbol_precisions(
        &self,
        symbols: &[Symbol],
    ) -> HftResult<Vec<BinanceSymbolPrecision>> {
        if !self.usdm {
            return Err(HftError::Config(
                "Binance USD-M exchangeInfo requires USD-M REST client".to_string(),
            ));
        }
        let response = self
            .client
            .get(self.exchange_info_path, None)
            .await
            .map_err(|error| {
                HftError::Network(format!(
                    "Binance USD-M exchangeInfo request failed: {error}"
                ))
            })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status, retry_after.as_deref(), &body));
        }
        let body = response.text().await.map_err(|error| {
            HftError::Network(format!(
                "Binance USD-M exchangeInfo body read failed: {error}"
            ))
        })?;
        parse_usdm_exchange_info_precisions(&body, symbols)
    }

    /// 測試連通性
    pub async fn ping(&self) -> HftResult<()> {
        let response = self
            .client
            .get(self.ping_path, None)
            .await
            .map_err(|e| HftError::Network(format!("ping 請求失敗: {}", e)))?;

        if response.status().is_success() {
            info!("Binance REST API ping 成功");
            Ok(())
        } else {
            Err(HftError::Network(format!(
                "ping 失敗: {}",
                response.status()
            )))
        }
    }

    /// 使用共用的 feature-gated JSON 解析
    #[inline]
    fn parse_json<T: DeserializeOwned>(text: &str) -> HftResult<T> {
        adapters_common::parse_json(text).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_response_preserves_retry_after() {
        let error = classify_http_error(
            429,
            Some("60"),
            r#"{"code":-1003,"msg":"Too many requests"}"#,
        );
        assert!(
            matches!(error, HftError::RateLimit(message) if message.contains("retry-after=60s"))
        );
    }

    #[test]
    fn usdm_uses_futures_rest_paths() {
        let client = BinanceRestClient::new().with_usdm();
        assert_eq!(client.depth_path, "/fapi/v1/depth");
        assert_eq!(client.ping_path, "/fapi/v1/ping");
        assert_eq!(client.klines_path, "/fapi/v1/klines");
        assert_eq!(client.exchange_info_path, "/fapi/v1/exchangeInfo");
        assert_eq!(client.max_kline_limit(), BINANCE_USDM_REST_KLINE_MAX_LIMIT);
        assert_eq!(client.client.cfg.base_url, REST_USDM_BASE_URL);
    }

    #[test]
    fn rest_kline_parser_extracts_quote_volume_excludes_open_bar_and_paginates_without_dups() {
        let sym = Symbol::new("ETHUSDT");
        let now_ms: u64 = 1_765_152_125_000;
        let page1 = r#"[
            [1765152000000,"200.0","201.0","199.0","201.0","30.0",1765152059999,"6015.0",150,"15.0","3007.5","0"],
            [1765152060000,"201.0","202.0","200.0","202.0","20.0",1765152119999,"4030.0",95,"10.0","2015.0","0"],
            [1765152120000,"202.0","203.0","201.0","202.5","10.0",1765152179999,"2025.0",40,"5.0","1012.5","0"]
        ]"#;
        let parsed1 = parse_rest_kline_page(&sym, VenueId::BINANCE_FUTURES, page1, now_ms).unwrap();
        assert_eq!(
            parsed1.len(),
            2,
            "currently open unclosed bar (close_time > now_ms) must be excluded"
        );
        assert_eq!(parsed1[0].open_time, 1_765_152_000_000_000);
        assert_eq!(parsed1[0].close_time, 1_765_152_060_000_000);
        assert_eq!(
            parsed1[0].quote_volume,
            Some(Decimal::from_str("6015.0").unwrap())
        );
        assert_eq!(parsed1[0].trade_count, 150);
        assert_eq!(parsed1[0].source_venue, Some(VenueId::BINANCE_FUTURES));
        assert!(parsed1[0].timestamps.local_receive.is_none());

        let earliest_ms = parsed1.iter().map(|b| b.open_time / 1_000).min();
        assert_eq!(
            plan_rest_kline_pagination_end_ms(earliest_ms),
            Some(1_765_151_999_999)
        );

        let page2 = r#"[
            [1765151940000,"199.0","200.0","198.0","200.0","40.0",1765151999999,"7980.0",210,"20.0","3990.0","0"],
            [1765152000000,"200.0","201.0","199.0","201.0","30.0",1765152059999,"6015.0",150,"15.0","3007.5","0"]
        ]"#;
        let parsed2 = parse_rest_kline_page(&sym, VenueId::BINANCE_FUTURES, page2, now_ms).unwrap();
        let mut combined = parsed1;
        combined.extend(parsed2);
        let merged = merge_and_dedup_warmup_bars(combined, 1500);
        assert_eq!(
            merged.len(),
            3,
            "boundary duplicate bar must be deduplicated"
        );
        assert_eq!(merged[0].open_time, 1_765_151_940_000_000);
        assert_eq!(merged[1].open_time, 1_765_152_000_000_000);
        assert_eq!(merged[2].open_time, 1_765_152_060_000_000);
        assert_eq!(
            merged[0].quote_volume,
            Some(Decimal::from_str("7980.0").unwrap())
        );
    }

    #[test]
    fn tail_catchup_plans_bounded_window_and_deduplicates_across_handoff() {
        let m0 = 1_765_152_000_000u64;
        assert_eq!(plan_tail_catchup_bars(m0, m0), 0);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + MINUTE_MS), 2);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 3 * MINUTE_MS), 4);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 200 * MINUTE_MS), 60);

        let make_bar = |sym: &str, open_ms: u64| AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: MINUTE_MS,
            open_time: open_ms * 1_000,
            close_time: (open_ms + MINUTE_MS) * 1_000,
            open: Price(Decimal::from(100)),
            high: Price(Decimal::from(101)),
            low: Price(Decimal::from(99)),
            close: Price(Decimal::from(100)),
            volume: Quantity(Decimal::from(10)),
            quote_volume: Some(Decimal::from(1000)),
            trade_count: 10,
            source_venue: Some(VenueId::BINANCE_FUTURES),
            timestamps: Default::default(),
        };

        let mut seen = HashMap::new();
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0)).is_some());
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("ETHUSDT", m0)).is_some());
        // Tail catch-up overlaps m0 (deduped) and forwards m1.
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0)).is_none());
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + MINUTE_MS)).is_some());
        // Live WS overlaps m1 (deduped) and forwards m2.
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + MINUTE_MS)).is_none());
        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0 + 2 * MINUTE_MS)).is_some()
        );
        assert!(filter_dedup_kline_bar(&mut seen, make_bar("ETHUSDT", m0 + MINUTE_MS)).is_some());
    }

    #[tokio::test]
    async fn fetch_symbol_warmup_bars_paginates_against_local_mock_rest_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let now_ms: u64 = 1_765_152_180_500; // current minute = 1765152180000
        let page1 = r#"[
            [1765152060000,"201.0","202.0","200.0","202.0","20.0",1765152119999,"4030.0",50,"10.0","2015.0","0"],
            [1765152120000,"202.0","203.0","201.0","202.5","15.0",1765152179999,"3037.5",40,"7.5","1518.75","0"],
            [1765152180000,"202.5","203.5","202.0","203.0","5.0",1765152239999,"1015.0",10,"2.5","507.5","0"]
        ]"#;
        let page2 = r#"[
            [1765152000000,"200.0","201.0","199.0","201.0","30.0",1765152059999,"6015.0",60,"15.0","3007.5","0"]
        ]"#;
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for body in [page1, page2] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 2048];
                let count = stream.read(&mut buf).unwrap();
                requests.push(String::from_utf8_lossy(&buf[..count]).to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });

        let client = BinanceRestClient::with_base_url(format!("http://{address}")).with_usdm();
        let bars = client
            .fetch_symbol_warmup_bars(&Symbol::new("BTCUSDT"), 3, now_ms, VenueId::BINANCE_FUTURES)
            .await
            .unwrap();
        let requests = server.join().unwrap();

        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with(
            "GET /fapi/v1/klines?symbol=BTCUSDT&interval=1m&limit=3&endTime=1765152179999 "
        ));
        assert!(requests[1].starts_with(
            "GET /fapi/v1/klines?symbol=BTCUSDT&interval=1m&limit=1&endTime=1765152059999 "
        ));
        assert_eq!(bars.len(), 3);
        assert_eq!(bars[0].open_time, 1_765_152_000_000_000);
        assert_eq!(bars[1].open_time, 1_765_152_060_000_000);
        assert_eq!(bars[2].open_time, 1_765_152_120_000_000);
        assert_eq!(
            bars[2].quote_volume,
            Some(Decimal::from_str("3037.5").unwrap())
        );
    }

    #[test]
    fn parse_usdm_exchange_info_precisions_extracts_filters_and_rejects_missing_or_inactive() {
        let body = r#"{
            "symbols": [
                {
                    "symbol": "BTCUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                        {"filterType": "LOT_SIZE", "minQty": "0.001", "stepSize": "0.001"},
                        {"filterType": "MIN_NOTIONAL", "notional": "100"}
                    ]
                },
                {
                    "symbol": "ETHUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.01"},
                        {"filterType": "LOT_SIZE", "minQty": "0.001", "stepSize": "0.001"},
                        {"filterType": "MIN_NOTIONAL", "notional": "20"}
                    ]
                },
                {
                    "symbol": "PAUSEDUSDT",
                    "contractType": "PERPETUAL",
                    "status": "BREAK",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.01"},
                        {"filterType": "LOT_SIZE", "minQty": "0.01", "stepSize": "0.01"},
                        {"filterType": "MIN_NOTIONAL", "notional": "5"}
                    ]
                }
            ]
        }"#;
        let precisions = parse_usdm_exchange_info_precisions(
            body,
            &[Symbol::new("BTCUSDT"), Symbol::new("ETHUSDT")],
        )
        .unwrap();
        assert_eq!(precisions.len(), 2);
        assert_eq!(precisions[0].symbol, "BTCUSDT");
        assert_eq!(precisions[0].tick_size, Decimal::new(1, 1));
        assert_eq!(precisions[0].qty_step, Decimal::new(1, 3));
        assert_eq!(precisions[0].min_order_qty, Decimal::new(1, 3));
        assert_eq!(precisions[0].min_notional_value, Decimal::from(100));
        assert_eq!(precisions[1].min_notional_value, Decimal::from(20));

        assert!(parse_usdm_exchange_info_precisions(body, &[Symbol::new("MISSINGUSDT")]).is_err());
        assert!(parse_usdm_exchange_info_precisions(body, &[Symbol::new("PAUSEDUSDT")]).is_err());
    }

    #[test]
    fn binance_symbol_precision_bridges_to_instrument_precision_and_rejects_invalid_steps() {
        let body = r#"{
            "symbols": [
                {
                    "symbol": "BTCUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                        {"filterType": "LOT_SIZE", "minQty": "0.001", "stepSize": "0.001"},
                        {"filterType": "MIN_NOTIONAL", "notional": "100"}
                    ]
                },
                {
                    "symbol": "DOGEUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.00001"},
                        {"filterType": "LOT_SIZE", "minQty": "1", "stepSize": "1"},
                        {"filterType": "MIN_NOTIONAL", "notional": "5"}
                    ]
                },
                {
                    "symbol": "ETHUSDT",
                    "contractType": "PERPETUAL",
                    "status": "TRADING",
                    "filters": [
                        {"filterType": "PRICE_FILTER", "tickSize": "0.01"},
                        {"filterType": "LOT_SIZE", "minQty": "0.001", "stepSize": "0.001"},
                        {"filterType": "MIN_NOTIONAL", "notional": "20"}
                    ]
                }
            ]
        }"#;
        let parsed = parse_usdm_exchange_info_precisions(
            body,
            &[
                Symbol::new("BTCUSDT"),
                Symbol::new("DOGEUSDT"),
                Symbol::new("ETHUSDT"),
            ],
        )
        .expect("valid Binance USD-M exchangeInfo");

        let btc = parsed[0].to_instrument_precision().expect("BTC precision");
        assert_eq!(btc.tick_size.exact(), Decimal::new(1, 1));
        assert_eq!(btc.lot_size.exact(), Decimal::new(1, 3));
        assert_eq!(btc.min_order_lots, LotQty::from_lots(1));
        assert_eq!(btc.min_notional_quote, Decimal::from(100));
        assert_eq!(btc.price_bounds, None);
        let btc_ticks = btc.parse_price_str("95123.4", RoundingMode::Exact).unwrap();
        assert_eq!(
            btc.price_to_decimal(btc_ticks).unwrap(),
            Decimal::from_str("95123.4").unwrap()
        );
        assert!(matches!(
            btc.parse_price_str("95123.45", RoundingMode::Exact),
            Err(PrecisionError::NotOnStep { .. })
        ));

        let doge = parsed[1].to_instrument_precision().expect("DOGE precision");
        assert_eq!(doge.tick_size.scale(), 5);
        assert_eq!(doge.tick_size.exact(), Decimal::new(1, 5));
        assert_eq!(doge.lot_size.exact(), Decimal::ONE);
        assert_eq!(doge.min_order_lots, LotQty::from_lots(1));
        assert_eq!(doge.min_notional_quote, Decimal::from(5));

        let eth = parsed[2].to_instrument_precision().expect("ETH precision");
        assert_eq!(eth.tick_size.exact(), Decimal::new(1, 2));
        assert_eq!(eth.lot_size.exact(), Decimal::new(1, 3));
        assert_eq!(eth.min_notional_quote, Decimal::from(20));

        // Negative invalid-step and invalid-floor cases
        let bad_tick = BinanceSymbolPrecision {
            tick_size: Decimal::ZERO,
            ..parsed[0].clone()
        };
        assert!(matches!(
            bad_tick.to_instrument_precision(),
            Err(PrecisionError::NonPositiveStep(_))
        ));

        let bad_qty_step = BinanceSymbolPrecision {
            qty_step: Decimal::new(-1, 3),
            ..parsed[0].clone()
        };
        assert!(matches!(
            bad_qty_step.to_instrument_precision(),
            Err(PrecisionError::NonPositiveStep(_))
        ));

        let bad_min_qty = BinanceSymbolPrecision {
            min_order_qty: Decimal::ZERO,
            ..parsed[0].clone()
        };
        assert!(matches!(
            bad_min_qty.to_instrument_precision(),
            Err(PrecisionError::InvalidMinOrderQty(_))
        ));

        let bad_min_notional = BinanceSymbolPrecision {
            min_notional_value: Decimal::from(-5),
            ..parsed[0].clone()
        };
        assert!(matches!(
            bad_min_notional.to_instrument_precision(),
            Err(PrecisionError::NegativeMinNotional(_))
        ));

        let excessive_scale = BinanceSymbolPrecision {
            tick_size: Decimal::new(1, 19),
            ..parsed[0].clone()
        };
        assert!(matches!(
            excessive_scale.to_instrument_precision(),
            Err(PrecisionError::StepScaleTooLarge { .. })
        ));
    }

    #[test]
    fn usdm_custom_rest_base_url_is_preserved() {
        let client = BinanceRestClient::with_base_url("http://localhost:18080").with_usdm();
        assert_eq!(client.client.cfg.base_url, "http://localhost:18080");
    }

    #[tokio::test]
    #[ignore = "requires live Binance network"]
    async fn test_ping() {
        let client = BinanceRestClient::new();
        let result = client.ping().await;
        assert!(result.is_ok(), "Binance ping 應該成功");
    }

    #[tokio::test]
    #[ignore = "requires live Binance network"]
    async fn test_get_depth() {
        let client = BinanceRestClient::new();
        let symbol = Symbol::new("BTCUSDT");
        let result = client.get_depth(&symbol, Some(10)).await;

        assert!(result.is_ok(), "獲取深度快照應該成功");

        if let Ok(depth) = result {
            assert!(!depth.bids.is_empty(), "買檔應該不為空");
            assert!(!depth.asks.is_empty(), "賣檔應該不為空");
            assert!(depth.last_update_id > 0, "更新 ID 應該大於 0");
        }
    }
}
