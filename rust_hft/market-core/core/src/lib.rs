//! Core primitives（契約最小集）
//! - Newtypes / IDs / Errors / Constants
//! - 穩定介面依賴最小化

#![forbid(unsafe_code)]

pub mod book_features;
pub mod clock;
pub mod displayed_liquidity;
pub mod error;
pub mod fixed_point;
pub mod latency;
pub mod signal_value;
pub mod tick_lot;
pub mod types;
pub mod unified_timestamp;

// 對外穩定導出
pub use book_features::{
    top5_book_features, top5_quantity_features, Top5BookFeatures, Top5QuantityFeatures, TOP5_DEPTH,
};
pub use clock::{Clock, FixedClock, SystemClock};
pub use displayed_liquidity::{
    BookBudget, DisplayedBookLevel, DisplayedBookSnapshot, DisplayedFill, MAX_DISPLAYED_BOOK_AGE_US,
};
pub use error::{HftError, HftResult};
pub use fixed_point::{FixedBps, FixedPrice, FixedQuantity};
pub use latency::{
    monotonic_micros, now_micros, LatencyCaptureBoundary, LatencyMeasurement, LatencyStage,
    LatencyStats, LatencyTracker, MicrosTimestamp,
};
pub use signal_value::SignalValue;
pub use tick_lot::{
    tick_lot_product_i128, DecimalStep, InstrumentPrecision, LotQty, LotSize, PrecisionError,
    RoundingMode, TickPrice, TickSize, MAX_STEP_SCALE,
};
pub use types::*;
pub use unified_timestamp::{
    ExchangeEventTimestamp, ExchangeTradeTimestamp, LocalReceiveTimestamp, MarketDataTimestamps,
    UnifiedTimestamp,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_price_precision_parsing() {
        // 测试高精度价格解析，确保不经过f64中间态
        let price_str = "67188.123456789012345";

        // 直接从字符串解析到Decimal
        let price = Price::from_str(price_str).unwrap();
        assert_eq!(price.to_string(), price_str);

        // 验证f64转换会丢失精度
        let price_via_f64 = price_str.parse::<f64>().unwrap();
        let price_from_f64 = Price::from_f64(price_via_f64).unwrap();

        // 直接解析的精度应该更高
        assert_ne!(price, price_from_f64);
        assert!(price.0.to_string().len() > price_from_f64.0.to_string().len());
    }

    #[test]
    fn test_quantity_precision_parsing() {
        // 测试高精度数量解析
        let qty_str = "0.123456789012345678";

        let qty = Quantity::from_str(qty_str).unwrap();
        assert_eq!(qty.to_string(), qty_str);

        // 验证精度保持
        let qty_via_f64 = qty_str.parse::<f64>().unwrap();
        let qty_from_f64 = Quantity::from_f64(qty_via_f64).unwrap();

        assert_ne!(qty, qty_from_f64);
    }

    #[test]
    fn test_unified_timestamp_creation() {
        let exchange_ts = 1_640_995_200_000_000_u64;
        let local_ts = 1_640_995_200_001_500_u64;

        let unified = UnifiedTimestamp::new(exchange_ts, local_ts);

        assert_eq!(unified.exchange_ts, exchange_ts);
        assert_eq!(unified.local_ts, local_ts);
        assert_eq!(unified.primary_ts(), exchange_ts); // 优先交易所时间

        assert_eq!(
            LocalReceiveTimestamp::new(local_ts)
                .latency_since_event(ExchangeEventTimestamp::new(exchange_ts)),
            1500
        );
    }

    #[test]
    fn test_unified_timestamp_fallback() {
        // 测试无交易所时间戳时的降级处理
        let local_ts = 1_640_995_200_001_500_u64;
        let unified = UnifiedTimestamp::local_only(local_ts);

        assert_eq!(unified.exchange_ts, 0);
        assert_eq!(unified.local_ts, local_ts);
        assert_eq!(unified.primary_ts(), local_ts); // 降级到本地时间
        assert_eq!(
            MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(local_ts)).exchange_event,
            None
        );
    }

    #[test]
    fn test_timestamp_validation() {
        let now = UnifiedTimestamp::current_timestamp();

        // 正常时间戳应该验证通过
        let normal = UnifiedTimestamp::new(now - 1000, now);
        assert!(normal.validate());

        // 过于未来的时间戳应该失败
        let far_future = UnifiedTimestamp::new(now + 120_000_000, now); // 2分钟后
        assert!(!far_future.validate());

        // 过于过去的时间戳应该失败
        let far_past = UnifiedTimestamp::new(now - 25 * 3600 * 1_000_000, now); // 25小时前
        assert!(!far_past.validate());
    }

    #[test]
    fn test_stale_detection() {
        let now = UnifiedTimestamp::current_timestamp();
        let old_ts = now - 10_000; // 10ms前

        let unified = UnifiedTimestamp::new(old_ts, now);

        // 5ms阈值 - 应该是陈旧的
        assert!(unified.is_stale(5_000));

        // 20ms阈值 - 不应该是陈旧的
        assert!(!unified.is_stale(20_000));
    }

    #[test]
    fn test_milliseconds_conversion() {
        let millis_ts = 1640995200000u64; // 2022-01-01 00:00:00 UTC in ms
        let unified = UnifiedTimestamp::from_millis(millis_ts);

        assert_eq!(unified.exchange_ts, millis_ts * 1000); // 转换为微秒
    }

    #[test]
    fn test_error_handling_invalid_price() {
        // 测试无效价格的错误处理
        let invalid_prices = vec![
            "",
            "invalid",
            "NaN",
            "Infinity",
            "-67188.123", // 负价格
            "0.0",        // 零价格
        ];

        for invalid_price in invalid_prices {
            let result = Price::from_str(invalid_price);
            assert!(result.is_err(), "应该拒绝无效价格: {}", invalid_price);
        }
    }

    #[test]
    fn test_error_handling_invalid_quantity() {
        // 测试无效数量的错误处理
        let invalid_quantities = vec![
            "", "invalid", "NaN", "Infinity", "-0.123", // 负数量
        ];

        for invalid_qty in invalid_quantities {
            let result = Quantity::from_str(invalid_qty);
            assert!(result.is_err(), "应该拒绝无效数量: {}", invalid_qty);
        }
    }

    #[test]
    fn fast_decimal_helpers_match_std_bit_for_bit() {
        use rust_decimal::prelude::ToPrimitive;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let samples = [
            "0",
            "0.0",
            "0.00000001",
            "1",
            "67188.10",
            "67188.123456789012345",
            "0.123456789012345678",
            "999999999999999999",
            "1000000000000000000",
            "-42.50",
            "1e-7",
            ".5",
            "123.",
            "",
            ".",
            "abc",
            "12.34.56",
        ];
        for s in samples {
            let fast = parse_decimal_fast(s);
            let std = Decimal::from_str(s);
            assert_eq!(fast.is_ok(), std.is_ok(), "ok mismatch for {s:?}");
            if let (Ok(f), Ok(d)) = (fast, std) {
                assert_eq!(f, d, "value mismatch for {s:?}");
                assert_eq!(f.scale(), d.scale(), "scale mismatch for {s:?}");
                assert_eq!(
                    decimal_to_f64_fast(f).map(f64::to_bits),
                    d.to_f64().map(f64::to_bits),
                    "f64 bits mismatch for {s:?}"
                );
            }
        }

        // Sweep mantissas & scales for decimal_to_f64_fast (must match exact IEEE-754 f64::from_str bit-for-bit)
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..5_000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let m = ((x >> 11) as i128) - ((1i128 << 52) / 2);
            let scale = (x % 23) as u32;
            let d = Decimal::from_i128_with_scale(m, scale);
            let exact_ieee = d.to_string().parse::<f64>().ok();
            assert_eq!(
                decimal_to_f64_fast(d).map(f64::to_bits),
                exact_ieee.map(f64::to_bits),
                "IEEE-754 f64 bits mismatch for m={m} scale={scale}"
            );
        }

        for step_str in [
            "0.0000001",
            "0.0001",
            "0.001",
            "0.01",
            "0.05",
            "0.25",
            "1",
            "10",
        ] {
            let step = DecimalStep::from_str_exact(step_str).unwrap();
            for ticks in [
                -10_000_000i64,
                -100,
                -1,
                0,
                1,
                10,
                100,
                10_000,
                5_000_100,
                i64::MAX / 100,
            ] {
                let fast = step.steps_to_decimal(ticks);
                let ref_dec = Decimal::from(ticks)
                    .checked_mul(step.exact())
                    .map(|v| v.normalize());
                assert_eq!(fast.ok(), ref_dec, "step={step_str} ticks={ticks}");
                if let (Ok(f), Some(r)) = (step.steps_to_decimal(ticks), ref_dec) {
                    assert_eq!(
                        f.scale(),
                        r.scale(),
                        "scale mismatch step={step_str} ticks={ticks}"
                    );
                }
            }
        }
    }
}
