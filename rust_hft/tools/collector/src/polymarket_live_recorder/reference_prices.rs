//! In-memory bounded history of reference prices (Binance, Chainlink 60s TWAP, Pyth).

use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::RwLock;

pub const CHAINLINK_TWAP_WINDOW_SECS: u64 = 60;
const REFERENCE_PRICE_HISTORY_CAPACITY: usize = 2_048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferencePriceSource {
    Binance,
    Chainlink,
    Pyth,
}

impl ReferencePriceSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binance => "binance",
            Self::Chainlink => "chainlink",
            Self::Pyth => "pyth",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceAssetClass {
    Crypto,
    Equity,
    Etf,
    Forex,
    PreciousMetal,
    Commodity,
}

impl ReferenceAssetClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crypto => "crypto",
            Self::Equity => "equity",
            Self::Etf => "etf",
            Self::Forex => "forex",
            Self::PreciousMetal => "precious_metal",
            Self::Commodity => "commodity",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReferencePriceKey {
    pub source: ReferencePriceSource,
    pub symbol: String,
}

#[derive(Debug, Clone)]
pub struct ReferencePriceSnapshot {
    pub key: ReferencePriceKey,
    pub asset_class: ReferenceAssetClass,
    pub value: Decimal,
    pub full_accuracy_value: Option<String>,
    pub source_timestamp: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub is_carried_forward: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChainlinkTwapPrice {
    pub symbol: String,
    pub timestamp: i64,
    pub value: Decimal,
    pub full_accuracy_value: String,
    pub window_seconds: u64,
    #[serde(default)]
    pub source: Option<String>,
}

pub type ReferencePriceRegistry =
    Arc<RwLock<HashMap<ReferencePriceKey, VecDeque<ReferencePriceSnapshot>>>>;

#[must_use]
pub fn new_reference_price_registry() -> ReferencePriceRegistry {
    Arc::new(RwLock::new(HashMap::new()))
}

#[must_use]
pub fn prefer_full_accuracy_decimal(value: Decimal, full_accuracy_value: Option<&str>) -> Decimal {
    full_accuracy_value
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(|raw| Decimal::from_str(raw).ok())
        .unwrap_or(value)
}

#[must_use]
pub fn parse_chainlink_twap_price(payload: &Value) -> Option<ChainlinkTwapPrice> {
    let mut price = serde_json::from_value::<ChainlinkTwapPrice>(payload.clone()).ok()?;
    if price.window_seconds != CHAINLINK_TWAP_WINDOW_SECS {
        return None;
    }
    if price
        .source
        .as_deref()
        .is_some_and(|source| !source.eq_ignore_ascii_case("chainlink"))
    {
        return None;
    }
    price.value = prefer_full_accuracy_decimal(price.value, Some(&price.full_accuracy_value));
    Some(price)
}

#[must_use]
pub fn normalize_reference_symbol(symbol: &str) -> String {
    symbol.trim().to_lowercase()
}

#[must_use]
pub fn market_symbol_to_binance_symbol(symbol: &str) -> String {
    normalize_reference_symbol(symbol)
}

#[must_use]
pub fn market_symbol_to_chainlink_symbol(symbol: &str) -> String {
    let normalized = normalize_reference_symbol(symbol);
    let base = normalized.strip_suffix("usdt").unwrap_or(&normalized);
    format!("{base}/usd")
}

#[must_use]
pub fn market_symbol_to_polybolt_crypto_symbol(symbol: &str) -> String {
    let normalized = normalize_reference_symbol(symbol);
    let base = normalized
        .strip_suffix("usdt")
        .or_else(|| normalized.strip_suffix("/usd"))
        .or_else(|| normalized.strip_suffix("usd"))
        .unwrap_or(&normalized);
    format!("{base}usd")
}

#[must_use]
pub fn polybolt_crypto_symbol_to_chainlink_symbol(symbol: &str) -> String {
    let normalized = normalize_reference_symbol(symbol);
    if normalized.contains('/') {
        return normalized;
    }
    if let Some(base) = normalized.strip_suffix("usd").filter(|base| !base.is_empty()) {
        return format!("{base}/usd");
    }
    normalized
}

#[must_use]
pub fn pyth_symbol(symbol: &str) -> String {
    normalize_reference_symbol(symbol)
}

#[must_use]
pub fn infer_pyth_asset_class(symbol: &str) -> ReferenceAssetClass {
    match pyth_symbol(symbol).as_str() {
        "qqq" | "spy" | "ewy" | "vxx" => ReferenceAssetClass::Etf,
        "eurusd" | "gbpusd" | "usdcad" | "usdjpy" | "usdkrw" => ReferenceAssetClass::Forex,
        "xauusd" | "xagusd" => ReferenceAssetClass::PreciousMetal,
        "wti" | "cc" | "ngd" => ReferenceAssetClass::Commodity,
        _ => ReferenceAssetClass::Equity,
    }
}

pub async fn upsert_reference_price(
    registry: &ReferencePriceRegistry,
    snapshot: ReferencePriceSnapshot,
) {
    let mut guard = registry.write().await;
    let history = guard.entry(snapshot.key.clone()).or_default();
    if history
        .back()
        .is_some_and(|current| current.source_timestamp > snapshot.source_timestamp)
    {
        return;
    }
    history.push_back(snapshot);
    if history.len() > REFERENCE_PRICE_HISTORY_CAPACITY {
        history.pop_front();
    }
}

pub async fn reference_price_at(
    registry: &ReferencePriceRegistry,
    source: ReferencePriceSource,
    symbol: &str,
    timestamp: DateTime<Utc>,
) -> Option<ReferencePriceSnapshot> {
    let key = ReferencePriceKey {
        source,
        symbol: normalize_reference_symbol(symbol),
    };
    let guard = registry.read().await;
    guard.get(&key).and_then(|history| {
        history
            .iter()
            .rev()
            .find(|snapshot| snapshot.source_timestamp == timestamp)
            .cloned()
    })
}
