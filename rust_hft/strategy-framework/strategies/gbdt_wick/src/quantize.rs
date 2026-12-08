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

pub fn quantize_entry_bid(
    raw_bid_px: f64,
    slot_notional_usd: f64,
    precision: &SymbolPrecision,
    under_alloc_warn_ratio: f64,
) -> Result<QuantizedEntry, EntrySkipReason> {
    let price = floor_to_tick(raw_bid_px, precision.tick_size);
    if !price.is_finite() || price <= 0.0 || !slot_notional_usd.is_finite() || slot_notional_usd <= 0.0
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
}
