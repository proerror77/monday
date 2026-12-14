#![allow(clippy::should_implement_trait)]
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

// 時間戳（微秒）
pub type Timestamp = u64;

// === 顯式 Venue 語義類型（Phase 1 重構）===

/// Dense per-engine / per-risk-manager instrument slot index for O(1) slice indexing on hot paths,
/// eliminating repeated `HashMap<Symbol / VenueSymbol, _>` lookups inside ticks and risk batches.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[repr(transparent)]
pub struct InstrumentSlot(pub u32);

impl InstrumentSlot {
    #[inline]
    pub const fn new(slot: u32) -> Self {
        Self(slot)
    }

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// 交易所/場所標識符（數值型，避免字串分配）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VenueId(pub u16);

impl VenueId {
    pub const BINANCE: VenueId = VenueId(1);
    pub const BITGET: VenueId = VenueId(2);
    pub const BYBIT: VenueId = VenueId(3);
    pub const HYPERLIQUID: VenueId = VenueId(5);
    pub const LIGHTER: VenueId = VenueId(7);
    pub const BACKPACK: VenueId = VenueId(8);
    pub const POLYMARKET: VenueId = VenueId(11);
    pub const BINANCE_SPOT: VenueId = VenueId(101);
    pub const BINANCE_TOKENIZED_SECURITIES: VenueId = VenueId(102);
    pub const BINANCE_FUTURES: VenueId = VenueId(103);
    pub const BINANCE_BROKERAGE_EQUITIES: VenueId = VenueId(104);
    pub const BINANCE_PREDICTION: VenueId = VenueId(105);
    pub const PREDICT_FUN: VenueId = VenueId(106);
    pub const BYBIT_LINEAR: VenueId = VenueId(107);
    pub const MOCK: VenueId = VenueId(99);

    pub fn is_futures(self) -> bool {
        matches!(self, Self::BINANCE_FUTURES | Self::BYBIT_LINEAR)
    }

    pub fn is_perp(self) -> bool {
        self.is_futures()
    }

    pub fn as_str(&self) -> &'static str {
        match *self {
            Self::BINANCE => "BINANCE",
            Self::BITGET => "BITGET",
            Self::BYBIT => "BYBIT",
            Self::HYPERLIQUID => "HYPERLIQUID",
            Self::LIGHTER => "LIGHTER",
            Self::BACKPACK => "BACKPACK",
            Self::POLYMARKET => "POLYMARKET",
            Self::BINANCE_SPOT => "BINANCE_SPOT",
            Self::BINANCE_TOKENIZED_SECURITIES => "BINANCE_TOKENIZED_SECURITIES",
            Self::BINANCE_FUTURES => "BINANCE_FUTURES",
            Self::BINANCE_BROKERAGE_EQUITIES => "BINANCE_BROKERAGE_EQUITIES",
            Self::BINANCE_PREDICTION => "BINANCE_PREDICTION",
            Self::PREDICT_FUN => "PREDICT_FUN",
            Self::BYBIT_LINEAR => "BYBIT_LINEAR",
            Self::MOCK => "MOCK",
            _ => "UNKNOWN",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "BINANCE" => Some(Self::BINANCE),
            "BITGET" => Some(Self::BITGET),
            "BYBIT" => Some(Self::BYBIT),
            "HYPERLIQUID" => Some(Self::HYPERLIQUID),
            "LIGHTER" => Some(Self::LIGHTER),
            "BACKPACK" => Some(Self::BACKPACK),
            "POLYMARKET" | "POLY_MARKET" | "POLY-MARKET" => Some(Self::POLYMARKET),
            "BINANCE_SPOT" | "BINANCE-SPOT" => Some(Self::BINANCE_SPOT),
            "BINANCE_TOKENIZED_SECURITIES" | "BINANCE-TOKENIZED-SECURITIES" | "BINANCE_BSTOCKS" => {
                Some(Self::BINANCE_TOKENIZED_SECURITIES)
            }
            "BINANCE_FUTURES" | "BINANCE-FUTURES" => Some(Self::BINANCE_FUTURES),
            "BINANCE_BROKERAGE_EQUITIES" | "BINANCE-BROKERAGE-EQUITIES" => {
                Some(Self::BINANCE_BROKERAGE_EQUITIES)
            }
            "BINANCE_PREDICTION" | "BINANCE-PREDICTION" | "W3W_PREDICTION" => {
                Some(Self::BINANCE_PREDICTION)
            }
            "PREDICT_FUN" | "PREDICT-FUN" => Some(Self::PREDICT_FUN),
            "BYBIT_LINEAR" | "BYBIT-LINEAR" | "BYBIT_FUTURES" | "BYBIT-FUTURES" => {
                Some(Self::BYBIT_LINEAR)
            }
            "MOCK" => Some(Self::MOCK),
            _ => None,
        }
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// 帳戶標識符（Phase 1：字串型，便於與外部系統對齊）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AccountId(pub String);

impl From<&str> for AccountId {
    fn from(s: &str) -> Self {
        AccountId(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AccountCapability {
    pub can_trade_crypto_spot: bool,
    pub can_trade_tokenized_securities: bool,
    pub can_trade_brokerage_equities: bool,
    pub jurisdiction: Option<String>,
    pub kyc_level: Option<String>,
}

impl Default for AccountCapability {
    fn default() -> Self {
        Self {
            can_trade_crypto_spot: true,
            can_trade_tokenized_securities: false,
            can_trade_brokerage_equities: false,
            jurisdiction: None,
            kyc_level: None,
        }
    }
}
impl From<String> for AccountId {
    fn from(s: String) -> Self {
        AccountId(s)
    }
}
impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 基礎交易對符號（不含場所前綴，用於跨所聚合）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaseSymbol(pub String);

impl BaseSymbol {
    pub fn new(symbol: impl Into<String>) -> Self {
        BaseSymbol(symbol.into())
    }

    /// 從帶場所前綴的 symbol 提取基礎符號
    /// 例如: "BINANCE:BTCUSDT" -> "BTCUSDT"
    pub fn from_venue_symbol(venue_symbol: &str) -> Self {
        if let Some(colon_pos) = venue_symbol.find(':') {
            BaseSymbol(venue_symbol[colon_pos + 1..].to_string())
        } else {
            BaseSymbol(venue_symbol.to_string())
        }
    }

    /// 構造帶場所前綴的完整符號
    pub fn to_venue_symbol(&self, venue: VenueId) -> String {
        format!("{}:{}", venue, self.0)
    }
}

impl fmt::Display for BaseSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for BaseSymbol {
    fn from(s: &str) -> Self {
        BaseSymbol::from_venue_symbol(s)
    }
}

impl From<String> for BaseSymbol {
    fn from(s: String) -> Self {
        BaseSymbol::from_venue_symbol(&s)
    }
}

// 注意：UnifiedTimestamp 已遷移至 `unified_timestamp` 模組，
// 並由 crate root 透過 `pub use unified_timestamp::UnifiedTimestamp` 導出。
// 請使用 `hft_core::UnifiedTimestamp`。

const POW10_F64: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Fast exact ASCII decimal parser for exchange wire prices/quantities.
///
/// Preserves exact `Decimal` scale and falls back to `Decimal::from_str` for
/// signed values, scientific notation, >18 significant digits, or malformed inputs.
#[inline]
pub fn parse_decimal_fast(s: &str) -> Result<Decimal, rust_decimal::Error> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len == 0 || len > 19 || bytes[0] == b'.' || bytes[len - 1] == b'.' {
        return Decimal::from_str(s);
    }
    let mut mantissa: u64 = 0;
    let mut scale: u32 = 0;
    let mut seen_dot = false;
    let mut digits: u32 = 0;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d < 10 {
            digits += 1;
            if digits > 18 {
                return Decimal::from_str(s);
            }
            mantissa = mantissa * 10 + u64::from(d);
            if seen_dot {
                scale += 1;
            }
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return Decimal::from_str(s);
        }
    }
    if digits == 0 {
        return Decimal::from_str(s);
    }
    Ok(Decimal::from_i128_with_scale(i128::from(mantissa), scale))
}

/// Fast IEEE-754 correctly-rounded `Decimal -> f64` conversion.
///
/// When `|mantissa| <= 2^53` and `scale <= 22`, both numerator and `10^scale` are
/// exact in `f64`, so a single hardware division is IEEE-754 bit-identical to
/// `Decimal::to_f64()` without intermediate string formatting.
#[inline]
pub fn decimal_to_f64_fast(value: Decimal) -> Option<f64> {
    let mantissa = value.mantissa();
    let scale = value.scale() as usize;
    if mantissa.unsigned_abs() <= (1u128 << 53) && scale < POW10_F64.len() {
        let num = mantissa as f64;
        if scale == 0 {
            Some(num)
        } else {
            Some(num / POW10_F64[scale])
        }
    } else {
        value.to_f64()
    }
}

// 價格/數量新型別（精確定點數學）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Price(pub Decimal);

impl Price {
    pub fn from_f64(v: f64) -> Result<Self, rust_decimal::Error> {
        Ok(Price(Decimal::try_from(v)?))
    }

    #[inline]
    pub fn from_str(s: &str) -> Result<Self, rust_decimal::Error> {
        let value = parse_decimal_fast(s)?;
        if value <= Decimal::ZERO {
            return Err(rust_decimal::Error::ConversionTo("Price".into()));
        }
        Ok(Price(value))
    }

    pub fn zero() -> Self {
        Price(Decimal::ZERO)
    }

    #[inline]
    pub fn to_f64(&self) -> Option<f64> {
        decimal_to_f64_fast(self.0)
    }
}

impl std::fmt::Display for Price {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Quantity(pub Decimal);

impl Quantity {
    pub fn from_f64(v: f64) -> Result<Self, rust_decimal::Error> {
        Ok(Quantity(Decimal::try_from(v)?))
    }

    #[inline]
    pub fn from_str(s: &str) -> Result<Self, rust_decimal::Error> {
        let value = parse_decimal_fast(s)?;
        if value <= Decimal::ZERO {
            return Err(rust_decimal::Error::ConversionTo("Quantity".into()));
        }
        Ok(Quantity(value))
    }

    pub fn zero() -> Self {
        Quantity(Decimal::ZERO)
    }

    #[inline]
    pub fn to_f64(&self) -> Option<f64> {
        decimal_to_f64_fast(self.0)
    }
}

impl std::fmt::Display for Quantity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// 符號/ID/Bps
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Symbol(Arc<str>);

impl Symbol {
    #[inline]
    pub fn new<S: AsRef<str>>(symbol: S) -> Self {
        Symbol(Arc::<str>::from(symbol.as_ref()))
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Symbol {
    fn default() -> Self {
        Symbol(Arc::<str>::from(""))
    }
}

impl std::fmt::Display for Symbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for Symbol {
    #[inline]
    fn from(value: &str) -> Self {
        Symbol::new(value)
    }
}

impl From<String> for Symbol {
    #[inline]
    fn from(value: String) -> Self {
        Symbol(Arc::<str>::from(value))
    }
}

impl From<Arc<str>> for Symbol {
    #[inline]
    fn from(value: Arc<str>) -> Self {
        Symbol(value)
    }
}

impl std::ops::Deref for Symbol {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

/// 場所+符號 組合鍵（用於保存 per-venue 訂單簿）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VenueSymbol {
    pub venue: VenueId,
    pub symbol: Symbol,
}

impl VenueSymbol {
    pub fn new(venue: VenueId, symbol: Symbol) -> Self {
        Self { venue, symbol }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AssetClass {
    #[default]
    Crypto,
    TokenizedSecurity,
    Equity,
    Etf,
    PreIpo,
    Rwa,
    PredictionMarket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ProductType {
    #[default]
    Spot,
    Futures,
    Perp,
    TokenizedSecuritySpot,
    BrokerageEquity,
    PredictionMarket,
}

impl ProductType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Spot => "SPOT",
            Self::Futures => "FUTURES",
            Self::Perp => "PERP",
            Self::TokenizedSecuritySpot => "TOKENIZED_SECURITY_SPOT",
            Self::BrokerageEquity => "BROKERAGE_EQUITY",
            Self::PredictionMarket => "PREDICTION_MARKET",
        }
    }
}

impl fmt::Display for ProductType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstrumentKey {
    pub venue: VenueId,
    pub product_type: ProductType,
    pub symbol: Symbol,
}

impl InstrumentKey {
    pub fn new(venue: VenueId, product_type: ProductType, symbol: Symbol) -> Self {
        Self {
            venue,
            product_type,
            symbol,
        }
    }

    pub fn from_spec(spec: &InstrumentSpec) -> Self {
        Self::new(spec.venue, spec.product_type, spec.symbol.clone())
    }

    pub fn from_venue_symbol(vs: &VenueSymbol, product_type: ProductType) -> Self {
        Self::new(vs.venue, product_type, vs.symbol.clone())
    }

    pub fn crypto_spot(symbol: Symbol, venue: VenueId) -> Self {
        Self::new(venue, ProductType::Spot, symbol)
    }

    pub fn tokenized_security_spot(symbol: Symbol, venue: VenueId) -> Self {
        Self::new(venue, ProductType::TokenizedSecuritySpot, symbol)
    }

    pub fn storage_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.venue.as_str(),
            self.product_type.as_str(),
            self.symbol.as_str()
        )
    }

    pub fn legacy_venue_symbol_key(&self) -> String {
        format!("{}:{}", self.venue.as_str(), self.symbol.as_str())
    }
}

impl fmt::Display for InstrumentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.storage_key())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum RegulatoryProfile {
    #[default]
    None,
    AdgmTokenizedSecurity,
    RestrictedJurisdiction,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct ComplianceContext {
    #[serde(default)]
    pub regulatory_profile: RegulatoryProfile,
    #[serde(default)]
    pub jurisdiction: Option<String>,
    #[serde(default)]
    pub eligibility_confirmed: bool,
    #[serde(default)]
    pub allow_tokenized_securities: bool,
    /// Executable top-of-book depth captured with the order decision.
    #[serde(default)]
    pub top_depth_usd: Option<rust_decimal::Decimal>,
    /// Spread captured with the order decision, in basis points.
    #[serde(default)]
    pub spread_bps: Option<rust_decimal::Decimal>,
    /// Corporate-action state from an authoritative reference-data source.
    #[serde(default)]
    pub corporate_action_active: Option<bool>,
    /// Identity of the authoritative compliance/market-quality evidence producer.
    #[serde(default)]
    pub evidence_source: Option<String>,
    /// Venue for which the evidence was produced.
    #[serde(default)]
    pub evidence_venue: Option<VenueId>,
    /// Local observation timestamp of the evidence, in microseconds since epoch.
    #[serde(default)]
    pub evidence_observed_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstrumentSpec {
    pub symbol: Symbol,
    pub venue: VenueId,
    #[serde(default)]
    pub asset_class: AssetClass,
    #[serde(default)]
    pub product_type: ProductType,
    #[serde(default)]
    pub regulatory_profile: RegulatoryProfile,
    #[serde(default)]
    pub underlying_symbol: Option<String>,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub quote_currency: Option<String>,
}

impl InstrumentSpec {
    pub fn crypto_spot(symbol: Symbol, venue: VenueId) -> Self {
        Self {
            symbol,
            venue,
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            regulatory_profile: RegulatoryProfile::None,
            underlying_symbol: None,
            issuer: None,
            quote_currency: None,
        }
    }

    pub fn tokenized_security_spot(symbol: Symbol, venue: VenueId) -> Self {
        Self {
            symbol,
            venue,
            asset_class: AssetClass::TokenizedSecurity,
            product_type: ProductType::TokenizedSecuritySpot,
            regulatory_profile: RegulatoryProfile::AdgmTokenizedSecurity,
            underlying_symbol: None,
            issuer: None,
            quote_currency: Some("USDT".to_string()),
        }
    }

    pub fn prediction_market_outcome(token_id: Symbol) -> Self {
        Self {
            symbol: token_id,
            venue: VenueId::BINANCE_PREDICTION,
            asset_class: AssetClass::PredictionMarket,
            product_type: ProductType::PredictionMarket,
            regulatory_profile: RegulatoryProfile::RestrictedJurisdiction,
            underlying_symbol: None,
            issuer: Some("Binance W3W Prediction".to_string()),
            quote_currency: Some("USDT".to_string()),
        }
    }

    pub fn polymarket_outcome(token_id: Symbol) -> Self {
        Self {
            symbol: token_id,
            venue: VenueId::POLYMARKET,
            asset_class: AssetClass::PredictionMarket,
            product_type: ProductType::PredictionMarket,
            regulatory_profile: RegulatoryProfile::RestrictedJurisdiction,
            underlying_symbol: None,
            issuer: Some("Polymarket".to_string()),
            quote_currency: Some("USDC".to_string()),
        }
    }

    pub fn predict_fun_outcome(token_id: Symbol) -> Self {
        Self {
            symbol: token_id,
            venue: VenueId::PREDICT_FUN,
            asset_class: AssetClass::PredictionMarket,
            product_type: ProductType::PredictionMarket,
            regulatory_profile: RegulatoryProfile::RestrictedJurisdiction,
            underlying_symbol: None,
            issuer: Some("Predict.fun".to_string()),
            quote_currency: Some("USDT".to_string()),
        }
    }

    pub fn instrument_key(&self) -> InstrumentKey {
        InstrumentKey::from_spec(self)
    }
}

#[cfg(test)]
mod instrument_key_tests {
    use super::*;

    #[test]
    fn crypto_spot_storage_key_includes_product_type() {
        let key = InstrumentKey::crypto_spot(Symbol::new("BTCUSDT"), VenueId::BINANCE);

        assert_eq!(key.storage_key(), "BINANCE:SPOT:BTCUSDT");
        assert_eq!(key.legacy_venue_symbol_key(), "BINANCE:BTCUSDT");
    }

    #[test]
    fn polymarket_outcome_has_stable_prediction_market_identity() {
        let spec = InstrumentSpec::polymarket_outcome(Symbol::new("123456789"));

        assert_eq!(VenueId::from_str("polymarket"), Some(VenueId::POLYMARKET));
        assert_eq!(spec.venue, VenueId::POLYMARKET);
        assert_eq!(spec.asset_class, AssetClass::PredictionMarket);
        assert_eq!(spec.product_type, ProductType::PredictionMarket);
        assert_eq!(
            spec.instrument_key().storage_key(),
            "POLYMARKET:PREDICTION_MARKET:123456789"
        );
    }

    #[test]
    fn tokenized_security_storage_key_is_distinct_from_crypto_spot() {
        let key = InstrumentKey::tokenized_security_spot(
            Symbol::new("TSLAUSDT"),
            VenueId::BINANCE_TOKENIZED_SECURITIES,
        );

        assert_eq!(
            key.storage_key(),
            "BINANCE_TOKENIZED_SECURITIES:TOKENIZED_SECURITY_SPOT:TSLAUSDT"
        );
    }

    #[test]
    fn instrument_spec_exposes_canonical_key() {
        let spec = InstrumentSpec::tokenized_security_spot(
            Symbol::new("AAPLUSDT"),
            VenueId::BINANCE_TOKENIZED_SECURITIES,
        );

        assert_eq!(
            spec.instrument_key().storage_key(),
            "BINANCE_TOKENIZED_SECURITIES:TOKENIZED_SECURITY_SPOT:AAPLUSDT"
        );
    }

    #[test]
    fn binance_prediction_has_explicit_venue_and_product_semantics() {
        let spec = InstrumentSpec::prediction_market_outcome(Symbol::new("112233"));

        assert_eq!(
            VenueId::from_str("binance-prediction"),
            Some(VenueId::BINANCE_PREDICTION)
        );
        assert_eq!(spec.venue, VenueId::BINANCE_PREDICTION);
        assert_eq!(spec.asset_class, AssetClass::PredictionMarket);
        assert_eq!(spec.product_type, ProductType::PredictionMarket);
        assert_eq!(
            spec.instrument_key().storage_key(),
            "BINANCE_PREDICTION:PREDICTION_MARKET:112233"
        );
    }

    #[test]
    fn predict_fun_has_explicit_venue_and_product_semantics() {
        let spec = InstrumentSpec::predict_fun_outcome(Symbol::new("yes-token"));

        assert_eq!(VenueId::from_str("predict-fun"), Some(VenueId::PREDICT_FUN));
        assert_eq!(spec.venue, VenueId::PREDICT_FUN);
        assert_eq!(spec.asset_class, AssetClass::PredictionMarket);
        assert_eq!(spec.product_type, ProductType::PredictionMarket);
        assert_eq!(spec.quote_currency.as_deref(), Some("USDT"));
        assert_eq!(
            spec.instrument_key().storage_key(),
            "PREDICT_FUN:PREDICTION_MARKET:yes-token"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrderId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Bps(pub Decimal);

impl Bps {
    pub fn from_f64(v: f64) -> Result<Self, rust_decimal::Error> {
        Ok(Bps(Decimal::try_from(v)?))
    }

    pub fn from_str(s: &str) -> Result<Self, rust_decimal::Error> {
        Ok(Bps(Decimal::from_str(s)?))
    }

    pub fn zero() -> Self {
        Bps(Decimal::ZERO)
    }

    pub fn to_f64(&self) -> Option<f64> {
        self.0.to_f64()
    }
}

// 市場方向/訂單型別/時效
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

/// 與舊版 API 相容的別名，允許現有程式碼繼續使用 `OrderSide`。
pub type OrderSide = Side;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderType {
    Market,
    Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeInForce {
    GTC,
    IOC,
    FOK,
    PostOnly,
}

impl fmt::Display for TimeInForce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::GTC => "GTC",
            Self::IOC => "IOC",
            Self::FOK => "FOK",
            Self::PostOnly => "PostOnly",
        };
        write!(f, "{s}")
    }
}

// （重複定義移除）
