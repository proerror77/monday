//! Exact fixed-point hot-path price/quantity primitives (`TickPrice`, `LotQty`)
//! and per-instrument precision contracts (`DecimalStep`, `InstrumentPrecision`).
//!
//! Hot-path arithmetic operates strictly on signed 64-bit integer ticks/lots and
//! 128-bit integer products. Boundary conversions use exact `rust_decimal::Decimal`
//! and integer arithmetic with zero `f64` usage.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

pub use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum supported base-10 scale for `DecimalStep` (`10^-18`).
pub const MAX_STEP_SCALE: u32 = 18;

const MAX_DECIMAL_SCALE: u32 = 28;
const I64_MIN_MAGNITUDE: u128 = (i64::MAX as u128) + 1;

/// Exact integer price measured in instrument ticks (`price = ticks * tick_size`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[repr(transparent)]
pub struct TickPrice(pub i64);

impl TickPrice {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn from_ticks(ticks: i64) -> Self {
        Self(ticks)
    }

    #[inline]
    pub const fn ticks(self) -> i64 {
        self.0
    }

    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    #[inline]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    #[inline]
    pub const fn checked_neg(self) -> Option<Self> {
        match self.0.checked_neg() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Overflow-free midpoint rounded toward negative infinity: `floor((bid + ask) / 2)`.
    #[inline]
    pub const fn mid_floor(bid: TickPrice, ask: TickPrice) -> TickPrice {
        TickPrice((bid.0 & ask.0) + ((bid.0 ^ ask.0) >> 1))
    }

    /// Exact spread in ticks (`ask - bid`), returning `None` on `i64` overflow.
    #[inline]
    pub const fn spread_ticks(bid: TickPrice, ask: TickPrice) -> Option<i64> {
        ask.0.checked_sub(bid.0)
    }

    /// Returns `true` when the book is locked or crossed (`bid >= ask`).
    #[inline]
    pub const fn is_crossed(bid: TickPrice, ask: TickPrice) -> bool {
        bid.0 >= ask.0
    }

    /// Exact branchless `i128` tick-lot product (`price.0 as i128 * qty.0 as i128`).
    #[inline]
    pub const fn tick_lot_product_i128(self, qty: LotQty) -> i128 {
        tick_lot_product_i128(self, qty)
    }
}

impl fmt::Display for TickPrice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Exact signed integer quantity measured in instrument lots (`qty = lots * lot_size`).
///
/// Sign convention: `> 0` long/buy, `< 0` short/sell, `0` flat.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[repr(transparent)]
pub struct LotQty(pub i64);

impl LotQty {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn from_lots(lots: i64) -> Self {
        Self(lots)
    }

    #[inline]
    pub const fn lots(self) -> i64 {
        self.0
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    #[inline]
    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    #[inline]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    #[inline]
    pub const fn checked_neg(self) -> Option<Self> {
        match self.0.checked_neg() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Returns the non-negative lot count, or `None` if `self.0 == i64::MIN`
    /// (whose magnitude cannot be represented as a positive `LotQty`).
    #[inline]
    pub const fn abs_lots(self) -> Option<u64> {
        match self.0.checked_abs() {
            Some(v) => Some(v as u64),
            None => None,
        }
    }
}

impl fmt::Display for LotQty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Exact, branchless, zero-overflow hot-path notional/PnL product in tick-lot units.
///
/// Since `|i64::MIN| * |i64::MIN| = 2^126 < i128::MAX`, this product can never overflow `i128`.
#[inline]
pub const fn tick_lot_product_i128(price: TickPrice, qty: LotQty) -> i128 {
    (price.0 as i128) * (qty.0 as i128)
}

/// Explicit rounding contract for decimal-to-step quantization at system boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RoundingMode {
    /// Reject any non-zero remainder (wire validation / settlement).
    Exact,
    /// Round toward negative infinity (bid price, conservative sizing).
    Floor,
    /// Round toward positive infinity (ask / passive TP sell / slippage cap).
    Ceil,
    /// Truncate toward zero (signed delta clamping).
    TowardZero,
    /// Round to nearest integer, ties to even (VWAP / mid display).
    NearestEven,
}

/// Errors produced by step construction, boundary parsing, quantization, or order sizing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PrecisionError {
    #[error("decimal step must be strictly positive, got {0}")]
    NonPositiveStep(Decimal),
    #[error("decimal step scale {scale} exceeds maximum supported scale {max}")]
    StepScaleTooLarge { scale: u32, max: u32 },
    #[error("decimal step mantissa exceeds i64 range: {0}")]
    StepMantissaOverflow(Decimal),
    #[error("invalid step representation: {0}")]
    InvalidStepValue(String),
    #[error("invalid decimal string: {0}")]
    InvalidDecimalString(String),
    #[error("value {value} is not an exact multiple of step {step}")]
    NotOnStep { value: Decimal, step: DecimalStep },
    #[error("fixed-point arithmetic or conversion overflow")]
    Overflow,
    #[error("price {price} outside allowed bounds [{min}, {max}]")]
    PriceOutOfBounds {
        price: TickPrice,
        min: TickPrice,
        max: TickPrice,
    },
    #[error("invalid price bounds: min {min} exceeds max {max}")]
    InvalidPriceBounds { min: TickPrice, max: TickPrice },
    #[error("invalid minimum order lots: {0}")]
    InvalidMinOrderLots(LotQty),
    #[error("invalid maximum order lots: {0}")]
    InvalidMaxOrderLots(LotQty),
    #[error("maximum order lots {max} is below minimum order lots {min}")]
    MaxOrderLotsBelowMin { min: LotQty, max: LotQty },
    #[error("invalid minimum order quantity: {0}")]
    InvalidMinOrderQty(Decimal),
    #[error("negative minimum notional: {0}")]
    NegativeMinNotional(Decimal),
    #[error("order price must be strictly positive, got {0}")]
    NonPositivePrice(Decimal),
    #[error("order notional must be strictly positive, got {0}")]
    NonPositiveNotional(Decimal),
    #[error("quantized lots {lots} is below minimum order lots {min}")]
    BelowMinOrderLots { lots: LotQty, min: LotQty },
    #[error("quantized notional {notional} is below minimum notional {min}")]
    BelowMinNotional { notional: Decimal, min: Decimal },
}

#[derive(Deserialize)]
struct DecimalStepRepr {
    exact: Decimal,
    mantissa: i64,
    scale: u32,
}

/// Strictly positive, normalized base-10 increment (`exact == mantissa * 10^(-scale)`).
///
/// Supports arbitrary decimal steps including non-powers-of-10 (`0.05`, `0.25`, `0.5`)
/// and high-precision altcoin ticks (`0.0000001`, down to `10^-18`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "DecimalStepRepr")]
pub struct DecimalStep {
    exact: Decimal,
    mantissa: i64,
    scale: u32,
}

impl TryFrom<DecimalStepRepr> for DecimalStep {
    type Error = PrecisionError;

    fn try_from(repr: DecimalStepRepr) -> Result<Self, Self::Error> {
        let step = DecimalStep::from_decimal(repr.exact)?;
        if repr.mantissa <= 0 || repr.scale > MAX_STEP_SCALE {
            return Err(PrecisionError::InvalidStepValue(format!(
                "mantissa={} scale={}",
                repr.mantissa, repr.scale
            )));
        }
        let reconstructed = Decimal::new(repr.mantissa, repr.scale).normalize();
        if reconstructed != step.exact {
            return Err(PrecisionError::InvalidStepValue(format!(
                "exact={} disagrees with {}e-{}",
                repr.exact, repr.mantissa, repr.scale
            )));
        }
        Ok(step)
    }
}

impl DecimalStep {
    /// Constructs a validated, normalized `DecimalStep` from `mantissa * 10^(-scale)`.
    pub fn new(mantissa: i64, scale: u32) -> Result<Self, PrecisionError> {
        if mantissa <= 0 {
            return Err(PrecisionError::NonPositiveStep(Decimal::new(
                mantissa,
                scale.min(MAX_DECIMAL_SCALE),
            )));
        }
        if scale > MAX_STEP_SCALE {
            return Err(PrecisionError::StepScaleTooLarge {
                scale,
                max: MAX_STEP_SCALE,
            });
        }
        Self::from_decimal(Decimal::new(mantissa, scale))
    }

    /// Constructs a validated, normalized `DecimalStep` from an exact `Decimal`.
    pub fn from_decimal(step: Decimal) -> Result<Self, PrecisionError> {
        if step <= Decimal::ZERO {
            return Err(PrecisionError::NonPositiveStep(step));
        }
        let exact = step.normalize();
        let scale = exact.scale();
        if scale > MAX_STEP_SCALE {
            return Err(PrecisionError::StepScaleTooLarge {
                scale,
                max: MAX_STEP_SCALE,
            });
        }
        let mantissa = i64::try_from(exact.mantissa())
            .map_err(|_| PrecisionError::StepMantissaOverflow(exact))?;
        if mantissa <= 0 {
            return Err(PrecisionError::NonPositiveStep(exact));
        }
        Ok(Self {
            exact,
            mantissa,
            scale,
        })
    }

    /// Parses an exact decimal wire string (e.g. `"0.0000001"`, `"0.05"`, `"100"`) into a step.
    pub fn from_str_exact(raw: &str) -> Result<Self, PrecisionError> {
        let dec = parse_decimal_str(raw)?;
        Self::from_decimal(dec)
    }

    #[inline]
    pub const fn exact(self) -> Decimal {
        self.exact
    }

    #[inline]
    pub const fn mantissa(self) -> i64 {
        self.mantissa
    }

    #[inline]
    pub const fn scale(self) -> u32 {
        self.scale
    }

    /// Quantizes `value` into an exact integer number of steps under `mode`.
    ///
    /// Uses exact `u128` scaled integer division and remainder comparison so repeating
    /// decimals and half-step ties never suffer decimal truncation drift.
    pub fn quantize_steps(self, value: Decimal, mode: RoundingMode) -> Result<i64, PrecisionError> {
        quantize_decimal_to_steps(value, self, mode)
    }

    /// Converts an exact integer step count back into a normalized `Decimal`.
    #[inline]
    pub fn steps_to_decimal(self, steps: i64) -> Result<Decimal, PrecisionError> {
        if steps == 0 {
            return Ok(Decimal::ZERO);
        }
        let mut scale = self.scale;
        if self.mantissa == 1 {
            let mut mag = steps.unsigned_abs();
            if scale > 0 && mag.is_multiple_of(10) {
                while scale >= 4 && mag.is_multiple_of(10_000) {
                    mag /= 10_000;
                    scale -= 4;
                }
                while scale > 0 && mag.is_multiple_of(10) {
                    mag /= 10;
                    scale -= 1;
                }
            }
            let signed = if steps < 0 {
                -(mag as i128)
            } else {
                mag as i128
            };
            return Ok(Decimal::from_i128_with_scale(signed, scale));
        }

        const MAX_DECIMAL_MANTISSA: u128 = 79_228_162_514_264_337_593_543_950_335;
        let raw = i128::from(steps) * i128::from(self.mantissa);
        let abs = raw.unsigned_abs();
        if abs <= u64::MAX as u128 {
            let mut mag = abs as u64;
            if scale > 0 && mag.is_multiple_of(10) {
                while scale >= 4 && mag.is_multiple_of(10_000) {
                    mag /= 10_000;
                    scale -= 4;
                }
                while scale > 0 && mag.is_multiple_of(10) {
                    mag /= 10;
                    scale -= 1;
                }
            }
            let signed = if raw < 0 { -(mag as i128) } else { mag as i128 };
            return Ok(Decimal::from_i128_with_scale(signed, scale));
        }

        let mut raw_mut = raw;
        while scale >= 4 && raw_mut % 10_000 == 0 {
            raw_mut /= 10_000;
            scale -= 4;
        }
        while scale > 0 && raw_mut % 10 == 0 {
            raw_mut /= 10;
            scale -= 1;
        }
        if raw_mut.unsigned_abs() <= MAX_DECIMAL_MANTISSA {
            Ok(Decimal::from_i128_with_scale(raw_mut, scale))
        } else {
            Err(PrecisionError::Overflow)
        }
    }
}

impl FromStr for DecimalStep {
    type Err = PrecisionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str_exact(s)
    }
}

impl fmt::Display for DecimalStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.exact)
    }
}

pub type TickSize = DecimalStep;
pub type LotSize = DecimalStep;

/// Canonical per-instrument fixed-point precision and order sizing bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentPrecision {
    pub tick_size: TickSize,
    pub lot_size: LotSize,
    /// Minimum order size in lots (`> 0` for CEX, or `0` when venue-dynamic such as Polymarket).
    pub min_order_lots: LotQty,
    pub max_order_lots: Option<LotQty>,
    /// Exact quote-currency minimum notional floor (e.g. `5` USDT).
    pub min_notional_quote: Decimal,
    /// Optional inclusive tick price bounds (e.g. `Some((0, 100))` for Polymarket `[0, 1]`).
    pub price_bounds: Option<(TickPrice, TickPrice)>,
}

impl InstrumentPrecision {
    /// Constructs and validates an `InstrumentPrecision`.
    pub fn new(
        tick_size: TickSize,
        lot_size: LotSize,
        min_order_lots: LotQty,
        max_order_lots: Option<LotQty>,
        min_notional_quote: Decimal,
        price_bounds: Option<(TickPrice, TickPrice)>,
    ) -> Result<Self, PrecisionError> {
        let precision = Self {
            tick_size,
            lot_size,
            min_order_lots,
            max_order_lots,
            min_notional_quote: min_notional_quote.normalize(),
            price_bounds,
        };
        precision.validate()?;
        Ok(precision)
    }

    /// Validates internal invariants on public fields.
    pub fn validate(&self) -> Result<(), PrecisionError> {
        if self.min_order_lots.0 < 0 {
            return Err(PrecisionError::InvalidMinOrderLots(self.min_order_lots));
        }
        if let Some(max_lots) = self.max_order_lots {
            if max_lots.0 <= 0 {
                return Err(PrecisionError::InvalidMaxOrderLots(max_lots));
            }
            if max_lots < self.min_order_lots {
                return Err(PrecisionError::MaxOrderLotsBelowMin {
                    min: self.min_order_lots,
                    max: max_lots,
                });
            }
        }
        if self.min_notional_quote.is_sign_negative() {
            return Err(PrecisionError::NegativeMinNotional(self.min_notional_quote));
        }
        if let Some((min, max)) = self.price_bounds {
            if min > max {
                return Err(PrecisionError::InvalidPriceBounds { min, max });
            }
        }
        Ok(())
    }

    /// Checks whether `price` satisfies `price_bounds` when configured.
    #[inline]
    pub fn check_price_bounds(&self, price: TickPrice) -> Result<(), PrecisionError> {
        if let Some((min, max)) = self.price_bounds {
            if min > max {
                return Err(PrecisionError::InvalidPriceBounds { min, max });
            }
            if price < min || price > max {
                return Err(PrecisionError::PriceOutOfBounds { price, min, max });
            }
        }
        Ok(())
    }

    /// Quantizes an exact `Decimal` price into `TickPrice` and validates `price_bounds`.
    pub fn quantize_price(
        &self,
        dec: Decimal,
        mode: RoundingMode,
    ) -> Result<TickPrice, PrecisionError> {
        let ticks = self.tick_size.quantize_steps(dec, mode)?;
        let price = TickPrice::from_ticks(ticks);
        self.check_price_bounds(price)?;
        Ok(price)
    }

    /// Converts a `TickPrice` back to a normalized exact `Decimal`.
    #[inline]
    pub fn price_to_decimal(&self, price: TickPrice) -> Result<Decimal, PrecisionError> {
        self.tick_size.steps_to_decimal(price.0)
    }

    /// Quantizes an exact signed `Decimal` quantity into `LotQty`.
    pub fn quantize_qty(&self, dec: Decimal, mode: RoundingMode) -> Result<LotQty, PrecisionError> {
        let lots = self.lot_size.quantize_steps(dec, mode)?;
        Ok(LotQty::from_lots(lots))
    }

    /// Converts a signed `LotQty` back to a normalized exact `Decimal`.
    #[inline]
    pub fn qty_to_decimal(&self, qty: LotQty) -> Result<Decimal, PrecisionError> {
        self.lot_size.steps_to_decimal(qty.0)
    }

    /// Parses a wire price string directly into `TickPrice` without any `f64` hop.
    pub fn parse_price_str(
        &self,
        raw: &str,
        mode: RoundingMode,
    ) -> Result<TickPrice, PrecisionError> {
        let dec = parse_decimal_str(raw)?;
        self.quantize_price(dec, mode)
    }

    /// Parses a wire quantity string directly into `LotQty` without any `f64` hop.
    pub fn parse_qty_str(&self, raw: &str, mode: RoundingMode) -> Result<LotQty, PrecisionError> {
        let dec = parse_decimal_str(raw)?;
        self.quantize_qty(dec, mode)
    }

    /// Converts a pre-accumulated integer tick-lot product sum (`sum(ticks * lots)`) into an
    /// exact normalized quote-currency `Decimal` in one shot without per-level `Decimal` math.
    #[inline]
    pub fn tick_lot_sum_to_decimal(&self, tick_lot_sum: i128) -> Option<Decimal> {
        if tick_lot_sum == 0 {
            return Some(Decimal::ZERO);
        }
        self.fast_product_to_decimal(tick_lot_sum)
    }

    /// Computes exact quote-currency notional `price * qty` via `i128` tick-lot product.
    pub fn notional_decimal(
        &self,
        price: TickPrice,
        qty: LotQty,
    ) -> Result<Decimal, PrecisionError> {
        let product = tick_lot_product_i128(price, qty);
        if product == 0 {
            return Ok(Decimal::ZERO);
        }

        if let Some(exact) = self.fast_product_to_decimal(product) {
            return Ok(exact);
        }

        let price_dec = self.price_to_decimal(price)?;
        let qty_dec = self.qty_to_decimal(qty)?;
        exact_decimal_mul(price_dec, qty_dec)
    }

    /// Computes exact quote-currency realized PnL `(exit - entry) * closed_lots`.
    ///
    /// Positive `closed_lots` represents closing a long position; negative `closed_lots`
    /// represents closing a short position.
    pub fn realized_pnl_decimal(
        &self,
        entry: TickPrice,
        exit: TickPrice,
        closed_lots: LotQty,
    ) -> Result<Decimal, PrecisionError> {
        let delta_ticks = (exit.0 as i128) - (entry.0 as i128);
        if delta_ticks == 0 || closed_lots.0 == 0 {
            return Ok(Decimal::ZERO);
        }

        if let Some(product) = delta_ticks.checked_mul(closed_lots.0 as i128) {
            if let Some(exact) = self.fast_product_to_decimal(product) {
                return Ok(exact);
            }
        }

        let delta_dec = Decimal::from(delta_ticks)
            .checked_mul(self.tick_size.exact())
            .map(|value| value.normalize())
            .ok_or(PrecisionError::Overflow)?;
        let qty_dec = self.qty_to_decimal(closed_lots)?;
        exact_decimal_mul(delta_dec, qty_dec)
    }

    /// Quantizes an order price and sizes the maximum whole-lot quantity whose exact
    /// notional does not exceed `max_notional`, respecting `min_order_lots`,
    /// `max_order_lots`, `min_notional_quote`, and `price_bounds`.
    pub fn quantize_order_by_notional(
        &self,
        raw_price: Decimal,
        max_notional: Decimal,
        price_mode: RoundingMode,
    ) -> Result<(TickPrice, LotQty, Decimal), PrecisionError> {
        self.validate()?;
        if max_notional <= Decimal::ZERO {
            return Err(PrecisionError::NonPositiveNotional(max_notional));
        }

        let price = self.quantize_price(raw_price, price_mode)?;
        if price.0 <= 0 {
            return Err(PrecisionError::NonPositivePrice(raw_price));
        }

        let notional_per_lot = self.notional_decimal(price, LotQty::from_lots(1))?;
        let raw_lots = match exact_floor_div_decimals_to_i64(max_notional, notional_per_lot) {
            Some(lots) => match self.max_order_lots {
                Some(max_lots) if lots > max_lots.0 => max_lots.0,
                _ => lots,
            },
            None => match self.max_order_lots {
                Some(max_lots) => max_lots.0,
                None => return Err(PrecisionError::Overflow),
            },
        };

        let qty = LotQty::from_lots(raw_lots);
        let effective_min_lots = if self.min_order_lots.0 > 0 {
            self.min_order_lots
        } else {
            LotQty::from_lots(1)
        };
        if qty < effective_min_lots {
            return Err(PrecisionError::BelowMinOrderLots {
                lots: qty,
                min: effective_min_lots,
            });
        }

        let notional = self.notional_decimal(price, qty)?;
        if notional < self.min_notional_quote {
            return Err(PrecisionError::BelowMinNotional {
                notional,
                min: self.min_notional_quote,
            });
        }

        Ok((price, qty, notional))
    }

    #[inline]
    fn fast_product_to_decimal(&self, product: i128) -> Option<Decimal> {
        if self.tick_size.scale() + self.lot_size.scale() > MAX_DECIMAL_SCALE {
            return None;
        }
        let unit = self.tick_size.exact().checked_mul(self.lot_size.exact())?;
        let prod_dec = Decimal::try_from_i128_with_scale(product, 0).ok()?;
        prod_dec.checked_mul(unit).map(|value| value.normalize())
    }
}

fn parse_decimal_str(raw: &str) -> Result<Decimal, PrecisionError> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(PrecisionError::InvalidDecimalString(raw.to_string()));
    }
    let parsed = if raw.contains(['e', 'E']) {
        Decimal::from_scientific(raw)
    } else {
        Decimal::from_str(raw)
    };
    parsed.map_err(|_| PrecisionError::InvalidDecimalString(raw.to_string()))
}

fn exact_decimal_mul(lhs: Decimal, rhs: Decimal) -> Result<Decimal, PrecisionError> {
    let lhs = lhs.normalize();
    let rhs = rhs.normalize();
    if lhs.is_zero() || rhs.is_zero() {
        return Ok(Decimal::ZERO);
    }
    if lhs.scale() + rhs.scale() > MAX_DECIMAL_SCALE {
        return Err(PrecisionError::Overflow);
    }
    let product = lhs.checked_mul(rhs).ok_or(PrecisionError::Overflow)?;
    if product.is_zero() {
        return Err(PrecisionError::Overflow);
    }
    Ok(product.normalize())
}

const POW10_U128: [u128; 29] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
    100_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000,
];

#[inline]
fn quantize_decimal_to_steps(
    value: Decimal,
    step: DecimalStep,
    mode: RoundingMode,
) -> Result<i64, PrecisionError> {
    let mantissa_signed = value.mantissa();
    if mantissa_signed == 0 {
        return Ok(0);
    }

    let is_neg = mantissa_signed < 0;
    let d_m = mantissa_signed.unsigned_abs();
    let d_s = value.scale();
    let s_m = step.mantissa() as u128;
    let s_s = step.scale();

    // Fast path for power-of-10 steps (`mantissa == 1`, e.g. 0.01, 0.001, 0.0001) when
    // `value` has no finer decimal places than `step`: exact multiply, zero 128-bit division.
    if s_m == 1 && d_s <= s_s {
        let shift = (s_s - d_s) as usize;
        let q = if shift == 0 {
            d_m
        } else {
            d_m.checked_mul(POW10_U128[shift])
                .ok_or(PrecisionError::Overflow)?
        };
        return if !is_neg {
            i64::try_from(q).map_err(|_| PrecisionError::Overflow)
        } else if q <= i64::MAX as u128 {
            Ok(-(q as i64))
        } else if q == I64_MIN_MAGNITUDE {
            Ok(i64::MIN)
        } else {
            Err(PrecisionError::Overflow)
        };
    }

    let (q_abs, has_rem, rem_cmp_half) = if d_s <= s_s {
        let shift = (s_s - d_s) as usize;
        let num = if shift == 0 {
            d_m
        } else {
            d_m.checked_mul(POW10_U128[shift])
                .ok_or(PrecisionError::Overflow)?
        };
        if num <= u64::MAX as u128 && s_m <= u64::MAX as u128 {
            let n64 = num as u64;
            let s64 = s_m as u64;
            let q = u128::from(n64 / s64);
            let rem = u128::from(n64 % s64);
            (q, rem != 0, (rem * 2).cmp(&s_m))
        } else {
            let q = num / s_m;
            let rem = num % s_m;
            (q, rem != 0, (rem * 2).cmp(&s_m))
        }
    } else {
        let shift = (d_s - s_s) as usize;
        let pow10 = POW10_U128[shift];
        match s_m.checked_mul(pow10) {
            Some(den) => {
                if d_m <= u64::MAX as u128 && den <= u64::MAX as u128 {
                    let n64 = d_m as u64;
                    let d64 = den as u64;
                    let q = u128::from(n64 / d64);
                    let rem = u128::from(n64 % d64);
                    (q, rem != 0, (rem * 2).cmp(&den))
                } else {
                    let q = d_m / den;
                    let rem = d_m % den;
                    (q, rem != 0, (rem * 2).cmp(&den))
                }
            }
            None => {
                // den >= 2^128 > 2^97 > 2 * d_m, so 0 < value / step < 1/2.
                (0, true, Ordering::Less)
            }
        }
    };

    let round_away_from_zero = match mode {
        RoundingMode::Exact => {
            if has_rem {
                return Err(PrecisionError::NotOnStep { value, step });
            }
            false
        }
        RoundingMode::TowardZero => false,
        RoundingMode::Floor => is_neg && has_rem,
        RoundingMode::Ceil => !is_neg && has_rem,
        RoundingMode::NearestEven => {
            if !has_rem {
                false
            } else {
                match rem_cmp_half {
                    Ordering::Less => false,
                    Ordering::Greater => true,
                    Ordering::Equal => q_abs % 2 == 1,
                }
            }
        }
    };

    let final_abs = if round_away_from_zero {
        q_abs.checked_add(1).ok_or(PrecisionError::Overflow)?
    } else {
        q_abs
    };

    if !is_neg {
        i64::try_from(final_abs).map_err(|_| PrecisionError::Overflow)
    } else if final_abs == 0 {
        Ok(0)
    } else if final_abs <= i64::MAX as u128 {
        Ok(-(final_abs as i64))
    } else if final_abs == I64_MIN_MAGNITUDE {
        Ok(i64::MIN)
    } else {
        Err(PrecisionError::Overflow)
    }
}

/// Exact `floor(numerator / denominator)` for strictly positive `Decimal` inputs,
/// returning `None` if the quotient exceeds `i64::MAX`.
fn exact_floor_div_decimals_to_i64(numerator: Decimal, denominator: Decimal) -> Option<i64> {
    let num = numerator.normalize();
    let den = denominator.normalize();
    let n_m = num.mantissa().unsigned_abs();
    let d_m = den.mantissa().unsigned_abs();
    if d_m == 0 {
        return None;
    }
    let n_s = num.scale();
    let d_s = den.scale();

    if n_s <= d_s {
        let shift = d_s - n_s;
        let mut q = n_m / d_m;
        let mut r = n_m % d_m;
        for _ in 0..shift {
            // d_m < 2^96 implies r < 2^96, so r * 10 < 2^100 never overflows u128.
            let r10 = r * 10;
            q = q.checked_mul(10)?.checked_add(r10 / d_m)?;
            r = r10 % d_m;
            if q > i64::MAX as u128 {
                return None;
            }
        }
        i64::try_from(q).ok()
    } else {
        let shift = n_s - d_s;
        let pow10 = 10_u128.pow(shift);
        match d_m.checked_mul(pow10) {
            Some(scaled_den) => i64::try_from(n_m / scaled_den).ok(),
            // scaled_den >= 2^128 > 2^96 > n_m, so exact floor quotient is 0.
            None => Some(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).expect("valid test decimal")
    }

    #[test]
    fn decimal_drift_elimination_zero_point_one_plus_zero_point_two() {
        let tick_steps = [
            "0.1",
            "0.01",
            "0.001",
            "0.0001",
            "0.0000001",
            "0.05",
            "0.25",
            "0.5",
        ];

        for tick_str in tick_steps {
            let tick = TickSize::from_str_exact(tick_str).expect("valid tick");
            let precision = InstrumentPrecision::new(
                tick,
                LotSize::new(1, 0).unwrap(),
                LotQty::from_lots(1),
                None,
                Decimal::ZERO,
                None,
            )
            .expect("valid precision");

            let one_tenth = dec("0.1");
            let two_tenths = dec("0.2");
            let three_tenths = dec("0.3");
            assert_eq!(one_tenth + two_tenths, three_tenths);

            // For steps that divide 0.1 and 0.2 evenly, prove exact tick addition and round-trip.
            if matches!(
                tick_str,
                "0.1" | "0.01" | "0.001" | "0.0001" | "0.0000001" | "0.05"
            ) {
                let t1 = precision
                    .parse_price_str("0.1", RoundingMode::Exact)
                    .expect("0.1 on tick");
                let t2 = precision
                    .parse_price_str("0.2", RoundingMode::Exact)
                    .expect("0.2 on tick");
                let t3 = precision
                    .parse_price_str("0.3", RoundingMode::Exact)
                    .expect("0.3 on tick");

                assert_eq!(t1.checked_add(t2), Some(t3));
                assert_eq!(precision.price_to_decimal(t1).unwrap(), one_tenth);
                assert_eq!(precision.price_to_decimal(t2).unwrap(), two_tenths);
                assert_eq!(precision.price_to_decimal(t3).unwrap(), three_tenths);
                assert_eq!(
                    precision
                        .price_to_decimal(t1.checked_add(t2).unwrap())
                        .unwrap(),
                    three_tenths
                );
            } else {
                // Non-divisors of 0.1 (0.25, 0.5): prove exact round-trip on multiples of 1*step + 2*step == 3*step
                // and exact rejection of 0.3 under RoundingMode::Exact.
                assert!(matches!(
                    precision.quantize_price(three_tenths, RoundingMode::Exact),
                    Err(PrecisionError::NotOnStep { .. })
                ));
                let s1 = tick.exact();
                let s2 = s1 + s1;
                let s3 = s1 + s2;
                let t1 = precision.quantize_price(s1, RoundingMode::Exact).unwrap();
                let t2 = precision.quantize_price(s2, RoundingMode::Exact).unwrap();
                let t3 = precision.quantize_price(s3, RoundingMode::Exact).unwrap();
                assert_eq!(t1, TickPrice(1));
                assert_eq!(t2, TickPrice(2));
                assert_eq!(t1.checked_add(t2), Some(t3));
                assert_eq!(precision.price_to_decimal(t3).unwrap(), s3.normalize());
            }
        }
    }

    #[test]
    fn bybit_linear_profiles_exact_round_trip_and_sizing() {
        // BTCUSDT: tick 0.1, lot 0.001, min_notional 5 USDT
        let btc = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("0.001").unwrap(),
            LotQty::from_lots(1),
            None,
            dec("5"),
            None,
        )
        .unwrap();
        let px = btc
            .parse_price_str("104321.5", RoundingMode::Exact)
            .unwrap();
        let qty = btc.parse_qty_str("0.125", RoundingMode::Exact).unwrap();
        assert_eq!(px, TickPrice(1_043_215));
        assert_eq!(qty, LotQty(125));
        assert_eq!(btc.price_to_decimal(px).unwrap(), dec("104321.5"));
        assert_eq!(btc.qty_to_decimal(qty).unwrap(), dec("0.125"));
        assert_eq!(btc.notional_decimal(px, qty).unwrap(), dec("13040.1875"));

        // Exact integer replacement of gbdt_wick $250 slot @ $140,000.04
        let (q_px, q_qty, q_notional) = btc
            .quantize_order_by_notional(dec("140000.04"), dec("250"), RoundingMode::Floor)
            .unwrap();
        assert_eq!(q_px, TickPrice(1_400_000));
        assert_eq!(q_qty, LotQty(1));
        assert_eq!(q_notional, dec("140"));

        // 1000PEPEUSDT: tick 0.0000001 (scale 7), lot 100
        let pepe = InstrumentPrecision::new(
            TickSize::from_str_exact("0.0000001").unwrap(),
            LotSize::from_str_exact("100").unwrap(),
            LotQty::from_lots(1),
            None,
            dec("5"),
            None,
        )
        .unwrap();
        let pepe_px = pepe
            .parse_price_str("0.0123457", RoundingMode::Exact)
            .unwrap();
        let pepe_qty = pepe.parse_qty_str("50000", RoundingMode::Exact).unwrap();
        assert_eq!(pepe_px, TickPrice(123_457));
        assert_eq!(pepe_qty, LotQty(500));
        assert_eq!(pepe.price_to_decimal(pepe_px).unwrap(), dec("0.0123457"));
        assert_eq!(pepe.qty_to_decimal(pepe_qty).unwrap(), dec("50000"));
        assert_eq!(
            pepe.notional_decimal(pepe_px, pepe_qty).unwrap(),
            dec("617.285")
        );

        // XRPUSDT: tick 0.0001, lot 0.1
        let xrp = InstrumentPrecision::new(
            TickSize::from_str_exact("0.0001").unwrap(),
            LotSize::from_str_exact("0.1").unwrap(),
            LotQty::from_lots(1),
            None,
            dec("5"),
            None,
        )
        .unwrap();
        let xrp_px = xrp.parse_price_str("2.4567", RoundingMode::Exact).unwrap();
        let xrp_qty = xrp.parse_qty_str("-123.4", RoundingMode::Exact).unwrap();
        assert_eq!(xrp_px, TickPrice(24_567));
        assert_eq!(xrp_qty, LotQty(-1_234));
        assert_eq!(xrp.qty_to_decimal(xrp_qty).unwrap(), dec("-123.4"));
        assert_eq!(
            xrp.notional_decimal(xrp_px, xrp_qty).unwrap(),
            dec("-303.15678")
        );

        // SOLUSDT: tick 0.01, lot 0.1
        let sol = InstrumentPrecision::new(
            TickSize::from_str_exact("0.01").unwrap(),
            LotSize::from_str_exact("0.1").unwrap(),
            LotQty::from_lots(1),
            None,
            dec("5"),
            None,
        )
        .unwrap();
        let sol_entry = sol.parse_price_str("185.25", RoundingMode::Exact).unwrap();
        let sol_exit = sol.parse_price_str("191.50", RoundingMode::Exact).unwrap();
        let sol_lots = sol.parse_qty_str("12.5", RoundingMode::Exact).unwrap();
        assert_eq!(
            sol.realized_pnl_decimal(sol_entry, sol_exit, sol_lots)
                .unwrap(),
            dec("78.125")
        );
        // Short position profit when exit < entry
        assert_eq!(
            sol.realized_pnl_decimal(sol_exit, sol_entry, sol_lots.checked_neg().unwrap())
                .unwrap(),
            dec("78.125")
        );
    }

    #[test]
    fn binance_usdm_profiles_exact_round_trip() {
        let profiles = [
            ("BTCUSDT", "0.1", "0.001", "98765.4", "0.357", "35259.2478"),
            ("DOGEUSDT", "0.00001", "1", "0.34567", "1500", "518.505"),
            ("ETHUSDT", "0.01", "0.001", "3456.78", "2.045", "7069.1151"),
        ];

        for (sym, tick_s, lot_s, px_s, qty_s, expected_notional) in profiles {
            let p = InstrumentPrecision::new(
                TickSize::from_str_exact(tick_s).unwrap(),
                LotSize::from_str_exact(lot_s).unwrap(),
                LotQty::from_lots(1),
                None,
                dec("5"),
                None,
            )
            .unwrap();
            let px = p.parse_price_str(px_s, RoundingMode::Exact).unwrap();
            let qty = p.parse_qty_str(qty_s, RoundingMode::Exact).unwrap();
            assert_eq!(p.price_to_decimal(px).unwrap(), dec(px_s), "{sym} px");
            assert_eq!(p.qty_to_decimal(qty).unwrap(), dec(qty_s), "{sym} qty");
            assert_eq!(
                p.notional_decimal(px, qty).unwrap(),
                dec(expected_notional),
                "{sym} notional"
            );
        }
    }

    #[test]
    fn polymarket_clob_bounds_and_dynamic_lot_precision() {
        for (tick_s, max_tick) in [("0.01", 100_i64), ("0.001", 1000_i64)] {
            let poly = InstrumentPrecision::new(
                TickSize::from_str_exact(tick_s).unwrap(),
                LotSize::from_str_exact("0.000001").unwrap(),
                LotQty::ZERO,
                None,
                Decimal::ZERO,
                Some((TickPrice::ZERO, TickPrice::from_ticks(max_tick))),
            )
            .unwrap();

            assert_eq!(
                poly.parse_price_str("0", RoundingMode::Exact).unwrap(),
                TickPrice::ZERO
            );
            assert_eq!(
                poly.parse_price_str("1", RoundingMode::Exact).unwrap(),
                TickPrice::from_ticks(max_tick)
            );
            assert_eq!(
                poly.parse_price_str("0.57", RoundingMode::Exact).unwrap(),
                TickPrice::from_ticks(if max_tick == 100 { 57 } else { 570 })
            );

            assert!(matches!(
                poly.parse_price_str("-0.01", RoundingMode::Exact),
                Err(PrecisionError::PriceOutOfBounds { .. })
            ));
            assert!(matches!(
                poly.parse_price_str("1.01", RoundingMode::Exact),
                Err(PrecisionError::PriceOutOfBounds { .. })
            ));

            let shares = poly
                .parse_qty_str("12.345678", RoundingMode::Exact)
                .unwrap();
            assert_eq!(shares, LotQty(12_345_678));
            assert_eq!(poly.qty_to_decimal(shares).unwrap(), dec("12.345678"));
        }
    }

    #[test]
    fn rounding_modes_positive_negative_and_exact_ties() {
        let p = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("0.1").unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();

        // Off-tick rejection in Exact mode
        assert!(matches!(
            p.parse_price_str("100.05", RoundingMode::Exact),
            Err(PrecisionError::NotOnStep { .. })
        ));
        assert_eq!(
            p.parse_price_str("100.05", RoundingMode::Floor).unwrap(),
            TickPrice(1000)
        );
        assert_eq!(
            p.parse_price_str("100.05", RoundingMode::Ceil).unwrap(),
            TickPrice(1001)
        );
        assert_eq!(
            p.parse_price_str("100.05", RoundingMode::TowardZero)
                .unwrap(),
            TickPrice(1000)
        );
        // Banker's rounding (NearestEven): 1000.5 -> 1000 (even), 1001.5 -> 1002 (even)
        assert_eq!(
            p.parse_price_str("100.05", RoundingMode::NearestEven)
                .unwrap(),
            TickPrice(1000)
        );
        assert_eq!(
            p.parse_price_str("100.15", RoundingMode::NearestEven)
                .unwrap(),
            TickPrice(1002)
        );

        // Signed negative quantities
        assert_eq!(
            p.parse_qty_str("-0.14", RoundingMode::Floor).unwrap(),
            LotQty(-2)
        );
        assert_eq!(
            p.parse_qty_str("-0.14", RoundingMode::Ceil).unwrap(),
            LotQty(-1)
        );
        assert_eq!(
            p.parse_qty_str("-0.14", RoundingMode::TowardZero).unwrap(),
            LotQty(-1)
        );
        assert_eq!(
            p.parse_qty_str("-0.15", RoundingMode::NearestEven).unwrap(),
            LotQty(-2)
        );
        assert_eq!(
            p.parse_qty_str("-0.25", RoundingMode::NearestEven).unwrap(),
            LotQty(-2)
        );
        assert_eq!(
            p.parse_qty_str("-0.05", RoundingMode::NearestEven).unwrap(),
            LotQty(0)
        );

        // Non-power-of-10 step (0.3) exact tie discrimination (immune to Decimal::div rounding)
        let step_03 = DecimalStep::from_str_exact("0.3").unwrap();
        assert_eq!(
            step_03
                .quantize_steps(dec("0.15"), RoundingMode::NearestEven)
                .unwrap(),
            0
        );
        assert_eq!(
            step_03
                .quantize_steps(dec("0.45"), RoundingMode::NearestEven)
                .unwrap(),
            2
        );
        assert_eq!(
            step_03
                .quantize_steps(
                    dec("0.1500000000000000000000000001"),
                    RoundingMode::NearestEven
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn hot_path_const_ops_overflow_and_boundary_safety() {
        assert_eq!(TickPrice::ZERO.ticks(), 0);
        assert_eq!(LotQty::ZERO.lots(), 0);
        assert!(LotQty::ZERO.is_zero());
        assert!(LotQty(5).is_positive());
        assert!(LotQty(-5).is_negative());

        // Checked and saturating arithmetic at i64 extremes
        assert_eq!(TickPrice(i64::MAX).checked_add(TickPrice(1)), None);
        assert_eq!(
            TickPrice(i64::MAX).saturating_add(TickPrice(1)),
            TickPrice(i64::MAX)
        );
        assert_eq!(TickPrice(i64::MIN).checked_sub(TickPrice(1)), None);
        assert_eq!(
            TickPrice(i64::MIN).saturating_sub(TickPrice(1)),
            TickPrice(i64::MIN)
        );
        assert_eq!(TickPrice(i64::MIN).checked_neg(), None);
        assert_eq!(LotQty(i64::MIN).checked_neg(), None);
        assert_eq!(LotQty(i64::MIN).abs_lots(), None);
        assert_eq!(LotQty(i64::MIN + 1).abs_lots(), Some(i64::MAX as u64));
        assert_eq!(LotQty(-42).abs_lots(), Some(42));
        assert_eq!(LotQty(42).abs_lots(), Some(42));
        assert_eq!(LotQty(0).abs_lots(), Some(0));

        // Overflow-free mid_floor across full i64 domain
        assert_eq!(
            TickPrice::mid_floor(TickPrice(i64::MAX), TickPrice(i64::MAX)),
            TickPrice(i64::MAX)
        );
        assert_eq!(
            TickPrice::mid_floor(TickPrice(i64::MAX - 1), TickPrice(i64::MAX)),
            TickPrice(i64::MAX - 1)
        );
        assert_eq!(
            TickPrice::mid_floor(TickPrice(i64::MIN), TickPrice(i64::MIN)),
            TickPrice(i64::MIN)
        );
        assert_eq!(
            TickPrice::mid_floor(TickPrice(i64::MIN), TickPrice(i64::MAX)),
            TickPrice(-1)
        );
        assert_eq!(
            TickPrice::mid_floor(TickPrice(-3), TickPrice(-2)),
            TickPrice(-3)
        );

        // spread_ticks & is_crossed
        assert_eq!(
            TickPrice::spread_ticks(TickPrice(100), TickPrice(105)),
            Some(5)
        );
        assert_eq!(
            TickPrice::spread_ticks(TickPrice(i64::MIN), TickPrice(i64::MAX)),
            None
        );
        assert!(!TickPrice::is_crossed(TickPrice(99), TickPrice(100)));
        assert!(TickPrice::is_crossed(TickPrice(100), TickPrice(100)));
        assert!(TickPrice::is_crossed(TickPrice(101), TickPrice(100)));

        // tick_lot_product_i128 never overflows even at i64::MIN * i64::MIN
        assert_eq!(
            tick_lot_product_i128(TickPrice(i64::MIN), LotQty(i64::MIN)),
            (i64::MIN as i128) * (i64::MIN as i128)
        );
        assert_eq!(
            TickPrice(i64::MAX).tick_lot_product_i128(LotQty(i64::MAX)),
            (i64::MAX as i128) * (i64::MAX as i128)
        );
    }

    #[test]
    fn step_validation_and_decimal_extremes() {
        assert!(matches!(
            DecimalStep::from_decimal(Decimal::ZERO),
            Err(PrecisionError::NonPositiveStep(_))
        ));
        assert!(matches!(
            DecimalStep::from_decimal(dec("-0.01")),
            Err(PrecisionError::NonPositiveStep(_))
        ));
        assert!(matches!(
            DecimalStep::new(0, 2),
            Err(PrecisionError::NonPositiveStep(_))
        ));
        assert!(matches!(
            DecimalStep::new(-5, 2),
            Err(PrecisionError::NonPositiveStep(_))
        ));
        assert!(matches!(
            DecimalStep::new(1, 19),
            Err(PrecisionError::StepScaleTooLarge { scale: 19, max: 18 })
        ));
        assert!(matches!(
            DecimalStep::from_str_exact("0.0000000000000000001"),
            Err(PrecisionError::StepScaleTooLarge { scale: 19, max: 18 })
        ));
        // Scale 18 succeeds
        let min_step = DecimalStep::from_str_exact("0.000000000000000001").unwrap();
        assert_eq!(min_step.scale(), 18);
        assert_eq!(min_step.mantissa(), 1);

        // Decimal::MAX quantization overflows i64 cleanly without panic
        let p = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("1").unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        assert_eq!(
            p.quantize_price(Decimal::MAX, RoundingMode::Floor),
            Err(PrecisionError::Overflow)
        );
        assert_eq!(
            p.quantize_price(Decimal::MIN, RoundingMode::Ceil),
            Err(PrecisionError::Overflow)
        );

        // Exact i64::MIN / i64::MAX boundaries on unit step
        let unit = DecimalStep::new(1, 0).unwrap();
        assert_eq!(
            unit.quantize_steps(Decimal::from(i64::MAX), RoundingMode::Exact)
                .unwrap(),
            i64::MAX
        );
        assert_eq!(
            unit.quantize_steps(Decimal::from(i64::MIN), RoundingMode::Exact)
                .unwrap(),
            i64::MIN
        );
        assert_eq!(
            unit.quantize_steps(dec("-9223372036854775807.5"), RoundingMode::Floor)
                .unwrap(),
            i64::MIN
        );
        assert_eq!(
            unit.quantize_steps(dec("-9223372036854775808.5"), RoundingMode::Floor),
            Err(PrecisionError::Overflow)
        );
        assert_eq!(
            unit.quantize_steps(dec("9223372036854775807.5"), RoundingMode::Ceil),
            Err(PrecisionError::Overflow)
        );

        // Invalid wire strings rejected
        for bad in ["", " 1.0", "1.0 ", "NaN", "Infinity", "abc"] {
            assert!(matches!(
                p.parse_price_str(bad, RoundingMode::Exact),
                Err(PrecisionError::InvalidDecimalString(_))
            ));
        }

        // Scientific notation parsed without f64
        let pepe_step = DecimalStep::from_str_exact("1e-7").unwrap();
        assert_eq!(pepe_step.exact(), dec("0.0000001"));
        assert_eq!(pepe_step.scale(), 7);
    }

    #[test]
    fn quantize_order_by_notional_exact_boundaries_and_rejections() {
        let btc = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("0.001").unwrap(),
            LotQty::from_lots(1),
            Some(LotQty::from_lots(100)),
            dec("5"),
            None,
        )
        .unwrap();

        // Below min_order_lots ($50 at $100,000 -> 0 lots < 1)
        assert_eq!(
            btc.quantize_order_by_notional(dec("100000"), dec("50"), RoundingMode::Floor),
            Err(PrecisionError::BelowMinOrderLots {
                lots: LotQty::ZERO,
                min: LotQty::from_lots(1),
            })
        );

        // Clamps cleanly at max_order_lots
        let (px, qty, notional) = btc
            .quantize_order_by_notional(dec("100000"), dec("100000000"), RoundingMode::Floor)
            .unwrap();
        assert_eq!(px, TickPrice(1_000_000));
        assert_eq!(qty, LotQty(100));
        assert_eq!(notional, dec("10000"));

        // Below min_notional_quote
        let tiny = InstrumentPrecision::new(
            TickSize::from_str_exact("0.01").unwrap(),
            LotSize::from_str_exact("1").unwrap(),
            LotQty::from_lots(1),
            None,
            dec("10"),
            None,
        )
        .unwrap();
        assert_eq!(
            tiny.quantize_order_by_notional(dec("4"), dec("9"), RoundingMode::Floor),
            Err(PrecisionError::BelowMinNotional {
                notional: dec("8"),
                min: dec("10"),
            })
        );

        // Exact 0.9 / (0.1 + 0.2) == 3 lots with zero float drift
        let exact_third = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("1").unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        let (p3, q3, n3) = exact_third
            .quantize_order_by_notional(dec("0.1") + dec("0.2"), dec("0.9"), RoundingMode::Exact)
            .unwrap();
        assert_eq!(p3, TickPrice(3));
        assert_eq!(q3, LotQty(3));
        assert_eq!(n3, dec("0.9"));

        // Non-positive price / notional rejected
        assert!(matches!(
            tiny.quantize_order_by_notional(Decimal::ZERO, dec("100"), RoundingMode::Floor),
            Err(PrecisionError::NonPositivePrice(_))
        ));
        assert!(matches!(
            tiny.quantize_order_by_notional(dec("10"), Decimal::ZERO, RoundingMode::Floor),
            Err(PrecisionError::NonPositiveNotional(_))
        ));
    }

    #[test]
    fn decimal_step_serde_round_trip_and_invariant_guard() {
        let step = DecimalStep::from_str_exact("0.05").unwrap();
        assert_eq!(step.mantissa(), 5);
        assert_eq!(step.scale(), 2);

        let repr_ok = DecimalStep::try_from(DecimalStepRepr {
            exact: dec("0.0500"),
            mantissa: 5,
            scale: 2,
        })
        .unwrap();
        assert_eq!(repr_ok, step);

        let repr_bad = DecimalStep::try_from(DecimalStepRepr {
            exact: dec("0.05"),
            mantissa: 7,
            scale: 2,
        });
        assert!(matches!(repr_bad, Err(PrecisionError::InvalidStepValue(_))));
    }

    #[test]
    fn property_quantize_round_trip_and_rounding_invariants() {
        let steps = [
            "0.1",
            "0.01",
            "0.001",
            "0.0001",
            "0.0000001",
            "0.05",
            "0.25",
            "0.5",
        ];
        let sample_ticks = [
            -10_000_000_000_i64,
            -123_456,
            -7,
            -2,
            -1,
            0,
            1,
            2,
            7,
            123_456,
            10_000_000_000,
        ];

        for step_s in steps {
            let step = DecimalStep::from_str_exact(step_s).unwrap();
            let sub_step = step.exact() / Decimal::from(4);

            for k in sample_ticks {
                let exact_val = step.steps_to_decimal(k).unwrap();
                assert_eq!(
                    step.quantize_steps(exact_val, RoundingMode::Exact).unwrap(),
                    k
                );
                assert_eq!(
                    step.quantize_steps(exact_val, RoundingMode::Floor).unwrap(),
                    k
                );
                assert_eq!(
                    step.quantize_steps(exact_val, RoundingMode::Ceil).unwrap(),
                    k
                );
                assert_eq!(
                    step.quantize_steps(exact_val, RoundingMode::TowardZero)
                        .unwrap(),
                    k
                );
                assert_eq!(
                    step.quantize_steps(exact_val, RoundingMode::NearestEven)
                        .unwrap(),
                    k
                );

                // Quarter-step offset above exact_val: strictly between k and k + 1.
                let off = exact_val + sub_step;
                assert!(matches!(
                    step.quantize_steps(off, RoundingMode::Exact),
                    Err(PrecisionError::NotOnStep { .. })
                ));
                let fl = step.quantize_steps(off, RoundingMode::Floor).unwrap();
                let ce = step.quantize_steps(off, RoundingMode::Ceil).unwrap();
                let tz = step.quantize_steps(off, RoundingMode::TowardZero).unwrap();
                let ne = step.quantize_steps(off, RoundingMode::NearestEven).unwrap();

                assert_eq!(fl, k);
                assert_eq!(ce, k + 1);
                assert!(fl <= tz && tz <= ce);
                assert!(fl <= ne && ne <= ce);
                assert!(step.steps_to_decimal(fl).unwrap() < off);
                assert!(off < step.steps_to_decimal(ce).unwrap());
                assert_eq!(ne, k);
            }
        }
    }

    #[test]
    fn property_mid_floor_matches_i128_euclidean_midpoint() {
        let edges = [
            i64::MIN,
            i64::MIN + 1,
            i64::MIN / 2,
            -1_000_001,
            -3,
            -2,
            -1,
            0,
            1,
            2,
            3,
            1_000_001,
            i64::MAX / 2,
            i64::MAX - 1,
            i64::MAX,
        ];

        for a in edges {
            for b in edges {
                let got = TickPrice::mid_floor(TickPrice(a), TickPrice(b)).ticks() as i128;
                let expected = (a as i128 + b as i128).div_euclid(2);
                assert_eq!(got, expected, "mid_floor({a}, {b}) mismatch");
            }
        }
    }

    #[test]
    fn property_quantize_order_by_notional_maximality_and_exactness() {
        let btc = InstrumentPrecision::new(
            TickSize::from_str_exact("0.1").unwrap(),
            LotSize::from_str_exact("0.001").unwrap(),
            LotQty::from_lots(1),
            Some(LotQty::from_lots(50_000)),
            dec("5"),
            None,
        )
        .unwrap();

        let prices = ["67123.45", "99999.99", "100000.0", "140000.04"];
        let budgets = ["140", "250", "800", "1234.56", "50000"];

        for px_s in prices {
            for budget_s in budgets {
                let budget = dec(budget_s);
                let (px, qty, notional) = btc
                    .quantize_order_by_notional(dec(px_s), budget, RoundingMode::Floor)
                    .unwrap();

                assert_eq!(notional, btc.notional_decimal(px, qty).unwrap());
                assert!(notional <= budget, "exceeded budget {budget_s}: {notional}");
                assert!(notional >= btc.min_notional_quote);
                assert!(qty >= btc.min_order_lots);

                let next_qty = qty.checked_add(LotQty::from_lots(1)).unwrap();
                if btc.max_order_lots.is_none_or(|max| next_qty <= max) {
                    let next_notional = btc.notional_decimal(px, next_qty).unwrap();
                    assert!(
                        next_notional > budget,
                        "sizing not maximal: next_notional={next_notional} <= budget={budget}"
                    );
                }
            }
        }
    }

    #[test]
    fn notional_and_pnl_extreme_scale_and_fallback_paths() {
        // Product exceeds 96-bit Decimal mantissa (10^30), but scaled notional (10^22) fits exactly.
        let high_vol = InstrumentPrecision::new(
            TickSize::from_str_exact("0.0001").unwrap(),
            LotSize::from_str_exact("0.0001").unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        let big_px = TickPrice(1_000_000_000_000_000); // 10^15 ticks = 10^11
        let big_qty = LotQty(1_000_000_000_000_000); // 10^15 lots = 10^11
        assert_eq!(
            high_vol.notional_decimal(big_px, big_qty).unwrap(),
            dec("10000000000000000000000")
        );

        // Scale 18 * Scale 18 = Scale 36 > 28: exact when factors cancel, error when unrepresentable.
        let ultra = InstrumentPrecision::new(
            TickSize::new(1, 18).unwrap(),
            LotSize::new(1, 18).unwrap(),
            LotQty::from_lots(1),
            None,
            Decimal::ZERO,
            None,
        )
        .unwrap();
        assert_eq!(
            ultra
                .notional_decimal(
                    TickPrice(1_000_000_000_000_000_000),
                    LotQty(1_000_000_000_000_000_000)
                )
                .unwrap(),
            Decimal::ONE
        );
        // 1e-18 * 1e-18 = 1e-36 cannot be represented in Decimal without underflowing to 0.
        assert_eq!(
            ultra.notional_decimal(TickPrice(1), LotQty(1)),
            Err(PrecisionError::Overflow)
        );
        assert_eq!(
            ultra.realized_pnl_decimal(TickPrice(0), TickPrice(1), LotQty(1)),
            Err(PrecisionError::Overflow)
        );
    }
}
