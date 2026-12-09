//! 高性能定点数运算
#![allow(clippy::should_implement_trait)]
//!
//! 为热路径提供快速的定点数算术，精度固定为6位小数
//! 内部使用 i64 表示，避免 Decimal 的堆分配和复杂运算

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 固定精度 (6位小数): 1.123456 -> 1123456
const SCALE: i64 = 1_000_000;
const SCALE_I128: i128 = 1_000_000;
const SCALE_DP: u32 = 6;
const BPS_MULTIPLIER_I128: i128 = 10_000;

#[inline]
fn saturate_i128_to_i64(value: i128) -> i64 {
    if value > i64::MAX as i128 {
        i64::MAX
    } else if value < i64::MIN as i128 {
        i64::MIN
    } else {
        value as i64
    }
}

#[inline]
fn decimal_to_scaled_i64(value: Decimal) -> i64 {
    value
        .checked_mul(Decimal::from(SCALE))
        .and_then(|scaled| scaled.round().to_i64())
        .unwrap_or_else(|| {
            if value.is_sign_negative() {
                i64::MIN
            } else {
                i64::MAX
            }
        })
}

#[inline]
fn scaled_i64_to_decimal(raw: i64) -> Decimal {
    Decimal::new(raw, SCALE_DP).normalize()
}

/// 高性能定点价格类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FixedPrice(i64);

impl FixedPrice {
    /// 零值常量
    pub const ZERO: FixedPrice = FixedPrice(0);

    /// 从精确 Decimal 创建（无 f64 中间态）
    #[inline]
    pub fn from_decimal(value: Decimal) -> Self {
        FixedPrice(decimal_to_scaled_i64(value))
    }

    /// 转为精确 Decimal（无 f64 中间态）
    #[inline]
    pub fn to_decimal(self) -> Decimal {
        scaled_i64_to_decimal(self.0)
    }

    /// 从 f64 创建 (内联，热路径优化)
    #[inline]
    pub fn from_f64(value: f64) -> Self {
        FixedPrice((value * SCALE as f64).round() as i64)
    }

    /// 从字符串创建 (非热路径)
    pub fn from_str(s: &str) -> Result<Self, std::num::ParseFloatError> {
        let value: f64 = s.parse()?;
        Ok(Self::from_f64(value))
    }

    /// 转为 f64 (用于边界输出)
    #[inline]
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }

    /// 快速加法 (内联，热路径)
    #[inline]
    pub fn add(self, other: FixedPrice) -> FixedPrice {
        FixedPrice(self.0 + other.0)
    }

    /// 快速减法 (内联，热路径)
    #[inline]
    pub fn sub(self, other: FixedPrice) -> FixedPrice {
        FixedPrice(self.0 - other.0)
    }

    /// 快速乘法（使用 i128 中间值避免大价格溢出）
    #[inline]
    pub fn mul(self, other: FixedPrice) -> FixedPrice {
        let scaled = (self.0 as i128 * other.0 as i128) / SCALE_I128;
        FixedPrice(saturate_i128_to_i64(scaled))
    }

    /// 带溢出检查的乘法
    #[inline]
    pub fn checked_mul(self, other: FixedPrice) -> Option<FixedPrice> {
        let scaled = (self.0 as i128 * other.0 as i128) / SCALE_I128;
        i64::try_from(scaled).ok().map(FixedPrice)
    }

    /// 快速除法（使用 i128 中间值并保护除零）
    #[inline]
    pub fn div(self, other: FixedPrice) -> FixedPrice {
        if other.0 == 0 {
            return FixedPrice::ZERO;
        }
        let scaled = (self.0 as i128 * SCALE_I128) / other.0 as i128;
        FixedPrice(saturate_i128_to_i64(scaled))
    }

    /// 带除零与溢出检查的除法
    #[inline]
    pub fn checked_div(self, other: FixedPrice) -> Option<FixedPrice> {
        if other.0 == 0 {
            return None;
        }
        let scaled = (self.0 as i128 * SCALE_I128) / other.0 as i128;
        i64::try_from(scaled).ok().map(FixedPrice)
    }

    /// 快速中间价计算（i128 防溢出）
    #[inline]
    pub fn mid(bid: FixedPrice, ask: FixedPrice) -> FixedPrice {
        let mid = (bid.0 as i128 + ask.0 as i128) / 2;
        FixedPrice(mid as i64)
    }

    /// 快速价差基点计算（使用 i128 中间值防止 BTC 等高价品种溢出，并保护 mid == 0）
    #[inline]
    pub fn spread_bps(bid: FixedPrice, ask: FixedPrice) -> FixedBps {
        let mid = (bid.0 as i128 + ask.0 as i128) / 2;
        if mid == 0 {
            return FixedBps::ZERO;
        }
        let spread = ask.0 as i128 - bid.0 as i128;
        let bps = (spread * BPS_MULTIPLIER_I128 * SCALE_I128) / mid;
        FixedBps(saturate_i128_to_i64(bps))
    }

    /// 带除零与溢出检查的价差基点计算
    #[inline]
    pub fn checked_spread_bps(bid: FixedPrice, ask: FixedPrice) -> Option<FixedBps> {
        let mid = (bid.0 as i128 + ask.0 as i128) / 2;
        if mid == 0 {
            return None;
        }
        let spread = ask.0 as i128 - bid.0 as i128;
        let bps = (spread * BPS_MULTIPLIER_I128 * SCALE_I128) / mid;
        i64::try_from(bps).ok().map(FixedBps)
    }

    /// 原始值访问 (内部优化使用)
    #[inline]
    pub fn raw(self) -> i64 {
        self.0
    }
}

/// 高性能定点数量类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FixedQuantity(i64);

impl FixedQuantity {
    pub const ZERO: FixedQuantity = FixedQuantity(0);

    #[inline]
    pub fn from_decimal(value: Decimal) -> Self {
        FixedQuantity(decimal_to_scaled_i64(value))
    }

    #[inline]
    pub fn to_decimal(self) -> Decimal {
        scaled_i64_to_decimal(self.0)
    }

    #[inline]
    pub fn from_f64(value: f64) -> Self {
        FixedQuantity((value * SCALE as f64).round() as i64)
    }

    pub fn from_str(s: &str) -> Result<Self, std::num::ParseFloatError> {
        let value: f64 = s.parse()?;
        Ok(Self::from_f64(value))
    }

    #[inline]
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }

    #[inline]
    pub fn add(self, other: FixedQuantity) -> FixedQuantity {
        FixedQuantity(self.0 + other.0)
    }

    #[inline]
    pub fn sub(self, other: FixedQuantity) -> FixedQuantity {
        FixedQuantity(self.0 - other.0)
    }

    #[inline]
    pub fn raw(self) -> i64 {
        self.0
    }
}

/// 高性能定点基点类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FixedBps(i64);

impl FixedBps {
    pub const ZERO: FixedBps = FixedBps(0);

    #[inline]
    pub fn from_decimal(value: Decimal) -> Self {
        FixedBps(decimal_to_scaled_i64(value))
    }

    #[inline]
    pub fn to_decimal(self) -> Decimal {
        scaled_i64_to_decimal(self.0)
    }

    #[inline]
    pub fn from_f64(value: f64) -> Self {
        FixedBps((value * SCALE as f64).round() as i64)
    }

    pub fn from_str(s: &str) -> Result<Self, std::num::ParseFloatError> {
        let value: f64 = s.parse()?;
        Ok(Self::from_f64(value))
    }

    #[inline]
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }

    #[inline]
    pub fn raw(self) -> i64 {
        self.0
    }
}

/// 与原有 Decimal 类型的精确转换函数 (无 f64 中间态)
impl From<crate::Price> for FixedPrice {
    fn from(price: crate::Price) -> Self {
        FixedPrice::from_decimal(price.0)
    }
}

impl From<FixedPrice> for crate::Price {
    fn from(fixed: FixedPrice) -> Self {
        crate::Price(fixed.to_decimal())
    }
}

impl From<crate::Quantity> for FixedQuantity {
    fn from(qty: crate::Quantity) -> Self {
        FixedQuantity::from_decimal(qty.0)
    }
}

impl From<FixedQuantity> for crate::Quantity {
    fn from(fixed: FixedQuantity) -> Self {
        crate::Quantity(fixed.to_decimal())
    }
}

impl From<crate::Bps> for FixedBps {
    fn from(bps: crate::Bps) -> Self {
        FixedBps::from_decimal(bps.0)
    }
}

impl From<FixedBps> for crate::Bps {
    fn from(fixed: FixedBps) -> Self {
        crate::Bps(fixed.to_decimal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_fixed_price_basic() {
        let p1 = FixedPrice::from_f64(123.456);
        let p2 = FixedPrice::from_f64(678.123);

        assert!((p1.to_f64() - 123.456).abs() < 0.000001);
        assert!((p2.to_f64() - 678.123).abs() < 0.000001);
    }

    #[test]
    fn test_fixed_price_arithmetic() {
        let p1 = FixedPrice::from_f64(100.0);
        let p2 = FixedPrice::from_f64(50.0);

        let sum = p1.add(p2);
        let diff = p1.sub(p2);
        let mid = FixedPrice::mid(p1, p2);

        assert!((sum.to_f64() - 150.0).abs() < 0.000001);
        assert!((diff.to_f64() - 50.0).abs() < 0.000001);
        assert!((mid.to_f64() - 75.0).abs() < 0.000001);
    }

    #[test]
    fn test_spread_bps() {
        let bid = FixedPrice::from_f64(100.0);
        let ask = FixedPrice::from_f64(100.1);

        let spread = FixedPrice::spread_bps(bid, ask);

        // 0.1 / 100.05 * 10000 ≈ 9.995 bps
        assert!((spread.to_f64() - 9.995).abs() < 0.01);
    }

    #[test]
    fn test_spread_bps_btc_100k_5k_spread_no_i64_overflow() {
        // BTC $100,000 mid with $5,000 spread ($97,500 bid / $102,500 ask):
        // spread = $5,000 -> previously overflowed i64::MAX once spread >= $922.34.
        let bid = FixedPrice::from(crate::Price(Decimal::from(97_500)));
        let ask = FixedPrice::from(crate::Price(Decimal::from(102_500)));

        let spread = FixedPrice::spread_bps(bid, ask);
        // 5000 / 100000 * 10000 = 500 bps exactly
        assert_eq!(spread.raw(), 500 * SCALE);
        assert_eq!(crate::Bps::from(spread).0, Decimal::from(500));

        // BTC $100,000 bid / $105,000 ask ($5,000 spread, mid = $102,500)
        let bid2 = FixedPrice::from(crate::Price(Decimal::from(100_000)));
        let ask2 = FixedPrice::from(crate::Price(Decimal::from(105_000)));
        let spread2 = FixedPrice::spread_bps(bid2, ask2);
        assert_eq!(spread2.raw(), 487_804_878);

        // Division-by-zero guard when mid == 0
        assert_eq!(
            FixedPrice::spread_bps(FixedPrice::ZERO, FixedPrice::ZERO),
            FixedBps::ZERO
        );
        assert_eq!(
            FixedPrice::checked_spread_bps(FixedPrice::ZERO, FixedPrice::ZERO),
            None
        );
    }

    #[test]
    fn test_mul_div_i128_no_overflow_and_div_zero_guard() {
        let btc = FixedPrice::from(crate::Price(Decimal::from(100_000)));
        let product = btc.mul(btc);
        // 100_000 * 100_000 = 10_000_000_000 (previously overflowed i64)
        assert_eq!(
            crate::Price::from(product).0,
            Decimal::from(10_000_000_000_i64)
        );
        assert_eq!(btc.checked_mul(btc), Some(product));

        let ratio = product.div(btc);
        assert_eq!(ratio, btc);
        assert_eq!(product.checked_div(btc), Some(btc));

        // Division by zero does not panic
        assert_eq!(btc.div(FixedPrice::ZERO), FixedPrice::ZERO);
        assert_eq!(btc.checked_div(FixedPrice::ZERO), None);
    }

    #[test]
    fn test_decimal_round_trip_eliminates_f64_hop() {
        // 17 significant digits: f64 loses the 6th decimal place, Decimal rescaling preserves it exactly.
        let exact_large = Decimal::from_str("10000000000.123456").unwrap();
        let fp = FixedPrice::from(crate::Price(exact_large));
        assert_eq!(fp.raw(), 10_000_000_000_123_456);
        assert_eq!(crate::Price::from(fp).0, exact_large);

        let fq = FixedQuantity::from(crate::Quantity(exact_large));
        assert_eq!(fq.raw(), 10_000_000_000_123_456);
        assert_eq!(crate::Quantity::from(fq).0, exact_large);

        let fb = FixedBps::from(crate::Bps(exact_large));
        assert_eq!(fb.raw(), 10_000_000_000_123_456);
        assert_eq!(crate::Bps::from(fb).0, exact_large);

        // Polymarket scale-6 compatibility: Decimal::new(bid.raw(), 6) matches exact input
        let poly_bid = FixedPrice::from(crate::Price(Decimal::from_str("0.57").unwrap()));
        assert_eq!(poly_bid.raw(), 570_000);
        assert_eq!(
            Decimal::new(poly_bid.raw(), 6).normalize(),
            Decimal::from_str("0.57").unwrap()
        );
    }
}
