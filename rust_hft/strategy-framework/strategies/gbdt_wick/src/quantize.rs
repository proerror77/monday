use crate::config::SymbolPrecision;

const SNAP_EPS: f64 = 1e-12;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuantizedEntry {
    pub price: f64,
    pub qty: f64,
    pub notional_usd: f64,
    pub under_allocated: bool,
    pub allocation_ratio: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntrySkipReason {
    InvalidPrice,
    BelowMinOrderQty,
    BelowMinNotional,
}

#[inline]
pub fn floor_to_tick(price: f64, tick_size: f64) -> f64 {
    if !price.is_finite() || !tick_size.is_finite() || tick_size <= 0.0 {
        return 0.0;
    }
    let steps = (price / tick_size + SNAP_EPS).floor();
    if steps <= 0.0 {
        0.0
    } else {
        steps * tick_size
    }
}

#[inline]
pub fn ceil_to_tick(price: f64, tick_size: f64) -> f64 {
    if !price.is_finite() || !tick_size.is_finite() || tick_size <= 0.0 {
        return 0.0;
    }
    let steps = (price / tick_size - SNAP_EPS).ceil();
    if steps <= 0.0 {
        0.0
    } else {
        steps * tick_size
    }
}

#[inline]
pub fn floor_to_step(raw_qty: f64, qty_step: f64) -> f64 {
    if !raw_qty.is_finite() || !qty_step.is_finite() || qty_step <= 0.0 {
        return 0.0;
    }
    let steps = (raw_qty / qty_step + SNAP_EPS).floor();
    if steps <= 0.0 {
        0.0
    } else {
        steps * qty_step
    }
}

#[inline]
pub fn quantize_ioc_sell_limit_px(
    ref_px: f64,
    slippage_bps: f64,
    ioc_slippage_cap_bps: f64,
    tick_size: f64,
) -> f64 {
    if !ref_px.is_finite()
        || ref_px <= 0.0
        || !tick_size.is_finite()
        || tick_size <= 0.0
        || !slippage_bps.is_finite()
        || !ioc_slippage_cap_bps.is_finite()
        || ioc_slippage_cap_bps < 0.0
    {
        return 0.0;
    }

    let eff_slippage_bps = slippage_bps.clamp(0.0, ioc_slippage_cap_bps);
    let target_px = ref_px * (1.0 - eff_slippage_bps * 1e-4);
    let floored = floor_to_tick(target_px, tick_size);
    let allowed_adverse = ref_px * ioc_slippage_cap_bps;
    if floored > 0.0 && (ref_px - floored) * 10_000.0 <= allowed_adverse {
        return floored;
    }

    let cap_px = ref_px * (1.0 - ioc_slippage_cap_bps * 1e-4);
    let mut ceiled = ceil_to_tick(cap_px, tick_size);
    if ceiled > 0.0
        && (ref_px - ceiled) * 10_000.0 > allowed_adverse
        && ceiled + tick_size <= ref_px
    {
        ceiled += tick_size;
    }
    if ceiled > ref_px {
        let ref_floor = floor_to_tick(ref_px, tick_size);
        if ref_floor > 0.0 {
            ceiled = ref_floor;
        }
    }
    ceiled
}

pub fn quantize_entry_bid(
    raw_bid_px: f64,
    slot_notional_usd: f64,
    precision: &SymbolPrecision,
    under_alloc_warn_ratio: f64,
) -> Result<QuantizedEntry, EntrySkipReason> {
    let price = floor_to_tick(raw_bid_px, precision.tick_size);
    if !price.is_finite()
        || price <= 0.0
        || !slot_notional_usd.is_finite()
        || slot_notional_usd <= 0.0
    {
        return Err(EntrySkipReason::InvalidPrice);
    }

    let raw_qty = slot_notional_usd / price;
    let mut qty = floor_to_step(raw_qty, precision.qty_step);
    // Guarantee we never exceed slot_notional_usd due to floating-point snapping.
    while qty > 0.0 && qty * price > slot_notional_usd + 1e-9 {
        qty = (qty - precision.qty_step).max(0.0);
    }

    if qty + SNAP_EPS < precision.min_order_qty {
        return Err(EntrySkipReason::BelowMinOrderQty);
    }
    let notional_usd = qty * price;
    if notional_usd + 1e-9 < precision.min_notional_value {
        return Err(EntrySkipReason::BelowMinNotional);
    }

    let allocation_ratio = notional_usd / slot_notional_usd;
    let under_allocated = allocation_ratio < under_alloc_warn_ratio;
    Ok(QuantizedEntry {
        price,
        qty,
        notional_usd,
        under_allocated,
        allocation_ratio,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_rounding_directions_and_exact_multiples() {
        assert!((floor_to_tick(1.15, 0.05) - 1.15).abs() < 1e-12);
        assert!((ceil_to_tick(1.15, 0.05) - 1.15).abs() < 1e-12);
        assert!((floor_to_tick(1.149, 0.05) - 1.10).abs() < 1e-12);
        assert!((ceil_to_tick(1.101, 0.05) - 1.15).abs() < 1e-12);
    }

    #[test]
    fn btc_under_allocation_warning_at_250_slot() {
        let btc = SymbolPrecision {
            symbol: "BTCUSDT".to_string(),
            tick_size: 0.1,
            qty_step: 0.001,
            min_order_qty: 0.001,
            min_notional_value: 5.0,
        };
        // $250 / $140_000 -> 0.001785 -> floors to 0.001 -> $140 notional = 56% < 60%
        let q = quantize_entry_bid(140_000.04, 250.0, &btc, 0.60).expect("quantized");
        assert!((q.price - 140_000.0).abs() < 1e-9);
        assert!((q.qty - 0.001).abs() < 1e-12);
        assert!((q.notional_usd - 140.0).abs() < 1e-9);
        assert!(q.under_allocated);
    }

    #[test]
    fn skips_below_min_order_qty_or_min_notional() {
        let btc = SymbolPrecision {
            symbol: "BTCUSDT".to_string(),
            tick_size: 0.1,
            qty_step: 0.001,
            min_order_qty: 0.001,
            min_notional_value: 5.0,
        };
        // $50 / $100_000 = 0.0005 -> floors to 0.0 -> BelowMinOrderQty
        assert_eq!(
            quantize_entry_bid(100_000.0, 50.0, &btc, 0.60),
            Err(EntrySkipReason::BelowMinOrderQty)
        );

        let tight_notional = SymbolPrecision {
            symbol: "TINYUSDT".to_string(),
            tick_size: 0.01,
            qty_step: 1.0,
            min_order_qty: 1.0,
            min_notional_value: 10.0,
        };
        assert_eq!(
            quantize_entry_bid(4.0, 9.0, &tight_notional, 0.60),
            Err(EntrySkipReason::BelowMinNotional)
        );
    }

    #[test]
    fn ioc_sell_limit_clamps_to_ceil_tick_when_floor_exceeds_slippage_cap() {
        // bid1 = 100.1, tick = 0.1, cap = 250 bps:
        // raw = 100.1 * 0.975 = 97.5975 -> floor_to_tick = 97.5 (259.74 bps > 250 bps!)
        // Must clamp up via ceil_to_tick to 97.6 (249.75 bps <= 250 bps, <= bid1).
        let px = quantize_ioc_sell_limit_px(100.1, 250.0, 250.0, 0.1);
        assert!((px - 97.6).abs() < 1e-12, "got {px}");
        let adverse_bps = (100.1 - px) / 100.1 * 10_000.0;
        assert!(adverse_bps <= 250.0, "adverse_bps={adverse_bps}");
        assert!(px <= 100.1);

        // Exact tick boundary at cap: 100.0 * 0.975 = 97.5 -> stays 97.5 (250.0 bps <= 250.0).
        let exact = quantize_ioc_sell_limit_px(100.0, 250.0, 250.0, 0.1);
        assert!((exact - 97.5).abs() < 1e-12, "got {exact}");

        // Below cap: floor_to_tick stays below cap -> 100.5 * 0.995 = 99.9975 -> 99.99 (50.75 bps <= 250).
        let below_cap = quantize_ioc_sell_limit_px(100.5, 50.0, 250.0, 0.01);
        assert!((below_cap - 99.99).abs() < 1e-12, "got {below_cap}");
    }

    #[test]
    fn quantize_boundary_equivalence_against_instrument_precision() {
        use hft_core::{InstrumentPrecision, LotQty, LotSize, RoundingMode, TickSize};
        use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let cases = [
            // (symbol, tick_str, step_str, min_qty_str, min_notional_str, raw_bid_str, slot_usd_str)
            ("BTCUSDT", "0.1", "0.001", "0.001", "5", "98000.07", "250"),
            ("ETHUSDT", "0.01", "0.001", "0.001", "5", "3412.567", "250"),
            ("SOLUSDT", "0.01", "0.1", "0.1", "5", "187.499", "250"),
            ("XRPUSDT", "0.0001", "0.1", "0.1", "5", "2.34567", "250"),
            ("DOGEUSDT", "0.00001", "1", "1", "5", "0.312456", "250"),
            (
                "1000PEPEUSDT",
                "0.0000001",
                "100",
                "100",
                "5",
                "0.01987654",
                "250",
            ),
        ];

        for (sym, tick_s, step_s, min_q_s, min_n_s, raw_bid_s, slot_s) in cases {
            let tick_dec = Decimal::from_str(tick_s).unwrap();
            let step_dec = Decimal::from_str(step_s).unwrap();
            let min_q_dec = Decimal::from_str(min_q_s).unwrap();
            let min_n_dec = Decimal::from_str(min_n_s).unwrap();
            let raw_bid_dec = Decimal::from_str(raw_bid_s).unwrap();
            let slot_dec = Decimal::from_str(slot_s).unwrap();

            let tick_size = TickSize::from_decimal(tick_dec).unwrap();
            let lot_size = LotSize::from_decimal(step_dec).unwrap();
            let min_order_lots = LotQty::from_lots(
                lot_size
                    .quantize_steps(min_q_dec, RoundingMode::Exact)
                    .unwrap(),
            );
            let precision = InstrumentPrecision::new(
                tick_size,
                lot_size,
                min_order_lots,
                None,
                min_n_dec,
                None,
            )
            .expect("valid InstrumentPrecision");
            let sym_prec = SymbolPrecision {
                symbol: sym.to_string(),
                tick_size: tick_dec.to_f64().unwrap(),
                qty_step: step_dec.to_f64().unwrap(),
                min_order_qty: min_q_dec.to_f64().unwrap(),
                min_notional_value: min_n_dec.to_f64().unwrap(),
            };

            // Verify floor/ceil tick equivalence (0 tick drift).
            let exact_floor_tick = precision
                .quantize_price(raw_bid_dec, RoundingMode::Floor)
                .unwrap();
            let f64_floor_px = floor_to_tick(raw_bid_dec.to_f64().unwrap(), sym_prec.tick_size);
            let f64_floor_tick = precision
                .quantize_price(
                    Decimal::from_f64(f64_floor_px).unwrap(),
                    RoundingMode::NearestEven,
                )
                .unwrap();
            assert_eq!(
                f64_floor_tick.ticks() - exact_floor_tick.ticks(),
                0,
                "{sym}: floor_to_tick drifted from InstrumentPrecision"
            );

            let exact_ceil_tick = precision
                .quantize_price(raw_bid_dec, RoundingMode::Ceil)
                .unwrap();
            let f64_ceil_px = ceil_to_tick(raw_bid_dec.to_f64().unwrap(), sym_prec.tick_size);
            let f64_ceil_tick = precision
                .quantize_price(
                    Decimal::from_f64(f64_ceil_px).unwrap(),
                    RoundingMode::NearestEven,
                )
                .unwrap();
            assert_eq!(
                f64_ceil_tick.ticks() - exact_ceil_tick.ticks(),
                0,
                "{sym}: ceil_to_tick drifted from InstrumentPrecision"
            );

            // Verify quantize_entry_bid matches InstrumentPrecision::quantize_order_by_notional (0 tick & 0 lot drift).
            let (ref_ticks, ref_lots, _ref_notional) = precision
                .quantize_order_by_notional(raw_bid_dec, slot_dec, RoundingMode::Floor)
                .expect("exact notional quantization");
            let q = quantize_entry_bid(
                raw_bid_dec.to_f64().unwrap(),
                slot_dec.to_f64().unwrap(),
                &sym_prec,
                0.60,
            )
            .expect("f64 quantized entry");
            let q_ticks = precision
                .quantize_price(
                    Decimal::from_f64(q.price).unwrap(),
                    RoundingMode::NearestEven,
                )
                .unwrap();
            let q_lots = precision
                .quantize_qty(Decimal::from_f64(q.qty).unwrap(), RoundingMode::NearestEven)
                .unwrap();
            assert_eq!(
                q_ticks.ticks() - ref_ticks.ticks(),
                0,
                "{sym}: entry price tick drift"
            );
            assert_eq!(
                q_lots.lots() - ref_lots.lots(),
                0,
                "{sym}: entry qty lot drift"
            );
        }
    }
}
