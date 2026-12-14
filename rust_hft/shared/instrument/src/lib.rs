#![forbid(unsafe_code)]

use hft_core::tick_lot::Decimal;
use hft_core::{
    AssetClass, InstrumentPrecision, LotQty, LotSize, PrecisionError, ProductType,
    RegulatoryProfile, RoundingMode, Symbol, TickPrice, TickSize, VenueId,
};
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::str::FromStr;
use thiserror::Error;

/// 唯一的交易品種識別子，例如 "BTCUSDT@binance"。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstrumentId(pub String);

impl InstrumentId {
    pub fn new<S: Into<String>>(s: S) -> Self {
        Self(s.into())
    }

    /// 解析 InstrumentId，回傳 `(Symbol, VenueId)`，格式需為 `SYMBOL@VENUE`。
    pub fn split(&self) -> Option<(Symbol, VenueId)> {
        let mut parts = self.0.split('@');
        let symbol = parts.next()?;
        let venue = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        VenueId::from_str(venue).map(|venue_id| (Symbol::new(symbol), venue_id))
    }

    /// 取得純 Symbol（忽略 venue）。
    pub fn symbol(&self) -> Option<Symbol> {
        self.split().map(|(symbol, _)| symbol)
    }

    /// 取得 VenueId。
    pub fn venue_id(&self) -> Option<VenueId> {
        self.split().map(|(_, venue)| venue)
    }
}

/// 交易品種的細節資訊：價格精度、單位、合約屬性等。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentMeta {
    pub symbol: Symbol,
    #[serde(
        deserialize_with = "venue_id_deserialize",
        serialize_with = "venue_id_serialize"
    )]
    pub venue: VenueId,
    pub base: String,
    pub quote: String,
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
    #[serde(deserialize_with = "deserialize_positive_step_decimal")]
    pub tick_size: Decimal,
    #[serde(deserialize_with = "deserialize_positive_step_decimal")]
    pub lot_size: Decimal,
    #[serde(default)]
    pub min_order_qty: Option<Decimal>,
    #[serde(default)]
    pub min_notional_value: Option<Decimal>,
    #[serde(default)]
    pub contract_multiplier: Option<f64>,
    #[serde(default)]
    pub leverage: Option<f64>,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

impl InstrumentMeta {
    /// Builds an exact `InstrumentPrecision` from catalog metadata with zero `f64` truncation.
    pub fn precision(&self) -> Result<InstrumentPrecision, PrecisionError> {
        let tick_size = TickSize::from_decimal(self.tick_size.normalize())?;
        let lot_size = LotSize::from_decimal(self.lot_size.normalize())?;
        let is_prediction_market = self.asset_class == AssetClass::PredictionMarket
            || self.product_type == ProductType::PredictionMarket;

        let min_order_lots = match self.min_order_qty {
            Some(min_qty) if min_qty.is_sign_negative() => {
                return Err(PrecisionError::InvalidMinOrderQty(min_qty));
            }
            Some(min_qty) if min_qty.is_zero() => LotQty::ZERO,
            Some(min_qty) => {
                LotQty::from_lots(lot_size.quantize_steps(min_qty, RoundingMode::Ceil)?)
            }
            None if is_prediction_market => LotQty::ZERO,
            None => LotQty::from_lots(1),
        };

        let min_notional_quote = match self.min_notional_value {
            Some(min_notional) if min_notional.is_sign_negative() => {
                return Err(PrecisionError::NegativeMinNotional(min_notional));
            }
            Some(min_notional) => min_notional.normalize(),
            None => Decimal::ZERO,
        };

        let price_bounds = if is_prediction_market {
            let max_tick =
                TickPrice::from_ticks(tick_size.quantize_steps(Decimal::ONE, RoundingMode::Exact)?);
            Some((TickPrice::ZERO, max_tick))
        } else {
            None
        };

        InstrumentPrecision::new(
            tick_size,
            lot_size,
            min_order_lots,
            None,
            min_notional_quote,
            price_bounds,
        )
    }
}

fn deserialize_positive_step_decimal<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    struct PositiveStepDecimalVisitor;

    impl<'de> serde::de::Visitor<'de> for PositiveStepDecimalVisitor {
        type Value = Decimal;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a positive exact decimal string or finite positive number")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if value.is_empty() || value.trim() != value {
                return Err(E::custom(format!(
                    "step value '{value}' cannot be empty or contain whitespace"
                )));
            }
            let dec = Decimal::from_str(value)
                .map_err(|err| E::custom(format!("invalid decimal step '{value}': {err}")))?;
            if dec <= Decimal::ZERO {
                return Err(E::custom(format!("step value '{value}' must be positive")));
            }
            Ok(dec.normalize())
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            self.visit_str(&value)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if value == 0 {
                return Err(E::custom("step value must be positive, got 0"));
            }
            Ok(Decimal::from(value))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if value <= 0 {
                return Err(E::custom(format!(
                    "step value must be positive, got {value}"
                )));
            }
            Ok(Decimal::from(value))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if !value.is_finite() {
                return Err(E::custom(format!("step value must be finite, got {value}")));
            }
            if value <= 0.0 {
                return Err(E::custom(format!(
                    "step value must be positive, got {value}"
                )));
            }
            let dec = Decimal::try_from(value)
                .map(|d| d.normalize())
                .map_err(|err| E::custom(format!("invalid numeric step '{value}': {err}")))?;
            if dec <= Decimal::ZERO {
                return Err(E::custom(format!(
                    "step value must be positive, got {value}"
                )));
            }
            Ok(dec)
        }
    }

    deserializer.deserialize_any(PositiveStepDecimalVisitor)
}

/// 交易所能力描述：支援的功能、限制等（跨 shared / runtime 的單一規範定義）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct VenueCapabilities {
    #[serde(default)]
    pub supports_incremental_book: bool,
    #[serde(default)]
    pub supports_private_ws: bool,
    #[serde(default)]
    pub allows_post_only: bool,
    #[serde(default)]
    pub max_subscriptions: Option<u32>,
    #[serde(default)]
    pub ws_order_placement: bool,
    #[serde(default)]
    pub snapshot_crc: bool,
    #[serde(default)]
    pub all_in_one_topics: bool,
    #[serde(default)]
    pub private_ws_heartbeat: bool,
    #[serde(default)]
    pub use_incremental_books: bool,
    #[serde(default)]
    pub dynamic_subscriptions: bool,
}

/// 交易所的連線資訊與能力。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VenueMeta {
    #[serde(
        deserialize_with = "venue_id_deserialize",
        serialize_with = "venue_id_serialize"
    )]
    pub venue_id: VenueId,
    pub name: String,
    pub rest_endpoint: Option<String>,
    pub ws_public_endpoint: Option<String>,
    pub ws_private_endpoint: Option<String>,
    #[serde(default)]
    pub capabilities: VenueCapabilities,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

/// YAML catalog 結構。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct InstrumentCatalogConfig {
    #[serde(default)]
    pub venues: Vec<VenueMeta>,
    #[serde(default)]
    pub instruments: Vec<InstrumentMeta>,
}

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("unknown instrument: {0}")]
    UnknownInstrument(String),
    #[error("unknown venue: {0}")]
    UnknownVenue(String),
}

/// 記憶體中的 instrument / venue 查詢介面。
pub struct InstrumentCatalog {
    venues: HashMap<VenueId, VenueMeta>,
    instruments: HashMap<InstrumentId, InstrumentMeta>,
}

impl InstrumentCatalog {
    pub fn new(config: InstrumentCatalogConfig) -> Self {
        let venues = config
            .venues
            .into_iter()
            .map(|meta| (meta.venue_id, meta))
            .collect();
        let instruments = config
            .instruments
            .into_iter()
            .map(|meta| {
                let id =
                    InstrumentId::new(format!("{}@{}", meta.symbol.as_str(), meta.venue.as_str()));
                (id, meta)
            })
            .collect();

        Self {
            venues,
            instruments,
        }
    }

    pub fn venue(&self, venue: &VenueId) -> Result<&VenueMeta, CatalogError> {
        self.venues
            .get(venue)
            .ok_or_else(|| CatalogError::UnknownVenue(venue.as_str().to_string()))
    }

    pub fn instrument(&self, id: &InstrumentId) -> Result<&InstrumentMeta, CatalogError> {
        self.instruments
            .get(id)
            .ok_or_else(|| CatalogError::UnknownInstrument(id.0.clone()))
    }

    pub fn instrument_for(
        &self,
        symbol: &Symbol,
        venue: &VenueId,
    ) -> Result<&InstrumentMeta, CatalogError> {
        let id = InstrumentId::new(format!("{}@{}", symbol.as_str(), venue.as_str()));
        self.instrument(&id)
    }

    /// 回傳 catalog 是否包含指定商品（忽略 venue）。
    pub fn has_symbol(&self, symbol: &Symbol) -> bool {
        self.instruments.values().any(|meta| &meta.symbol == symbol)
    }

    /// 檢查特定 venue 下是否存在該商品。
    pub fn has_instrument(&self, symbol: &Symbol, venue: &VenueId) -> bool {
        self.instruments
            .values()
            .any(|meta| &meta.symbol == symbol && &meta.venue == venue)
    }

    /// 取得指定 venue 的所有 InstrumentId。
    pub fn instrument_ids_for_venue(&self, venue: &VenueId) -> Vec<InstrumentId> {
        self.instruments
            .iter()
            .filter_map(|(id, meta)| {
                if &meta.venue == venue {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Iterates over all loaded catalog instruments.
    pub fn instruments(&self) -> impl Iterator<Item = &InstrumentMeta> {
        self.instruments.values()
    }
}

fn venue_id_deserialize<'de, D>(deserializer: D) -> Result<VenueId, D::Error>
where
    D: Deserializer<'de>,
{
    struct VenueIdVisitor;

    impl<'de> serde::de::Visitor<'de> for VenueIdVisitor {
        type Value = VenueId;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("string (e.g. BINANCE) 或數值 venue id")
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(VenueId(value as u16))
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            VenueId::from_str(value).ok_or_else(|| E::custom(format!("未知的 venue_id: {}", value)))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            self.visit_str(&value)
        }
    }

    deserializer.deserialize_any(VenueIdVisitor)
}

fn venue_id_serialize<S>(venue: &VenueId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(venue.as_str())
}

#[cfg(test)]
mod tests;
