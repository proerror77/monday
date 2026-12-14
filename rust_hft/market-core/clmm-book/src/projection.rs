#![forbid(unsafe_code)]

use crate::*;
use alloy_primitives::{U256, U512};
use hft_core::{
    tick_lot::{InstrumentPrecision, LotQty, RoundingMode, TickPrice},
    Price, Quantity,
};
use ports::BookLevel;
use rust_decimal::Decimal;

const MIN_SWAPPABLE_SQRT_RATIO: U256 = MIN_SQRT_RATIO.wrapping_add(U256::ONE);
const MAX_SWAPPABLE_SQRT_RATIO: U256 = MAX_SQRT_RATIO.wrapping_sub(U256::ONE);

#[derive(Debug, Clone, Copy)]
pub struct Depth {
    pub levels: usize,
    /// Optional exact-input cap per level, in raw base units for bids and quote units for asks.
    pub bid_input: Option<U256>,
    pub ask_input: Option<U256>,
}

impl Depth {
    pub fn levels(levels: usize) -> Self {
        Self {
            levels,
            bid_input: None,
            ask_input: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawTotals {
    pub base: U256,
    pub quote: U256,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectedBook {
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
    pub bid_totals: RawTotals,
    pub ask_totals: RawTotals,
}

// Keep the rational in wide integers until the final Decimal conversion.
// Round prices outward, never overstate executable size.
fn decimal(n: U512, d: U512, up: bool) -> Result<Decimal, ClmmError> {
    if d.is_zero() {
        return Err(ClmmError::Precision);
    }
    for scale in (0..=28).rev() {
        let Some(scaled) = n.checked_mul(U512::from(10u128.pow(scale))) else {
            continue;
        };
        let q = if up { scaled.div_ceil(d) } else { scaled / d };
        if q.bit_len() <= 96 && !q.is_zero() {
            return Decimal::try_from_i128_with_scale(q.to::<u128>() as i128, scale)
                .map_err(|_| ClmmError::Precision);
        }
    }
    Err(ClmmError::Precision)
}

fn units(spec: PoolSpec) -> (U512, U512) {
    let [a, b] = spec
        .tokens()
        .map(|(_, d)| U512::from(10u128.pow(u32::from(d))));
    if spec.inverted() {
        (b, a)
    } else {
        (a, b)
    }
}

pub fn mid_price(pool: &ClmmPoolState) -> Result<Price, ClmmError> {
    let (base, quote) = units(pool.spec);
    let square: U512 = pool.sqrt_price_x96.widening_mul(pool.sqrt_price_x96);
    let one = U512::ONE << 192usize;
    let (n, d) = if pool.spec.inverted() {
        (one, square)
    } else {
        (square, one)
    };
    Ok(Price(decimal(
        n.checked_mul(base).ok_or(ClmmError::Arithmetic)?,
        d.checked_mul(quote).ok_or(ClmmError::Arithmetic)?,
        false,
    )?))
}

pub fn project_l2_book(pool: &ClmmPoolState, depth: Depth) -> Result<ProjectedBook, ClmmError> {
    if pool.ticks.is_empty() || depth.levels == 0 {
        return Ok(ProjectedBook::default());
    }
    let mid = mid_price(pool)?;
    let (bids, bid_totals) = walk(pool, depth.levels, true, depth.bid_input, mid)?;
    let (asks, ask_totals) = walk(pool, depth.levels, false, depth.ask_input, mid)?;
    Ok(ProjectedBook {
        bids,
        asks,
        bid_totals,
        ask_totals,
    })
}

fn walk(
    pool: &ClmmPoolState,
    levels: usize,
    bid: bool,
    cap: Option<U256>,
    mid: Price,
) -> Result<(Vec<BookLevel>, RawTotals), ClmmError> {
    let down = bid != pool.spec.inverted();
    let (base_unit, quote_unit) = units(pool.spec);
    let (mut tick, mut price, mut liquidity) = (
        pool.current_tick,
        pool.sqrt_price_x96,
        pool.active_liquidity,
    );
    let mut previous = mid;
    let mut totals = RawTotals::default();
    let mut result = Vec::new();
    let limit = cap.unwrap_or(U256::MAX);
    let (mut gross, mut output) = (U256::ZERO, U256::ZERO);
    while result.len() < levels && pool.next_initialized_tick(tick, down).is_some() {
        if (down && price <= MIN_SWAPPABLE_SQRT_RATIO)
            || (!down && price >= MAX_SWAPPABLE_SQRT_RATIO)
        {
            break;
        }
        let (boundary, initialized) = pool.next_initialized_tick_within_one_word(tick, down);
        let boundary_price = get_sqrt_ratio_at_tick(boundary)?;
        let target = if down {
            boundary_price.max(MIN_SWAPPABLE_SQRT_RATIO)
        } else {
            boundary_price.min(MAX_SWAPPABLE_SQRT_RATIO)
        };
        let step = compute_swap_step(price, target, liquidity, limit - gross, pool.swap_fee(down))?;
        gross = gross
            .checked_add(step.amount_in)
            .and_then(|v| v.checked_add(step.fee_amount))
            .filter(|v| *v <= limit)
            .ok_or(ClmmError::Arithmetic)?;
        output = output
            .checked_add(step.amount_out)
            .ok_or(ClmmError::Arithmetic)?;
        price = step.sqrt_price_next;
        // A clamped target stops short of the boundary and cannot cross its liquidity.
        if price == boundary_price {
            tick = boundary - i32::from(down);
            if initialized {
                liquidity = pool.ticks[&boundary].cross(liquidity, down)?;
            } else if gross < limit {
                // Round each word separately, but keep one budget and L2 level.
                continue;
            }
        }
        if !output.is_zero() {
            let (base, quote) = if bid {
                (gross, output)
            } else {
                (output, gross)
            };
            let n = U512::from(quote)
                .checked_mul(base_unit)
                .ok_or(ClmmError::Arithmetic)?;
            let d = U512::from(base)
                .checked_mul(quote_unit)
                .ok_or(ClmmError::Arithmetic)?;
            let effective = Price(decimal(n, d, !bid)?);
            if (bid && effective >= previous) || (!bid && effective <= previous) {
                return Err(ClmmError::Precision);
            }
            let quantity = Quantity(decimal(U512::from(base), base_unit, false)?);
            result.push(BookLevel {
                price: effective,
                quantity,
            });
            previous = effective;
            totals.base = totals.base.checked_add(base).ok_or(ClmmError::Arithmetic)?;
            totals.quote = totals
                .quote
                .checked_add(quote)
                .ok_or(ClmmError::Arithmetic)?;
            (gross, output) = (U256::ZERO, U256::ZERO);
        } else if gross == limit || price != target {
            break;
        }
    }
    Ok((result, totals))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickBook {
    pub bids: Vec<(TickPrice, LotQty)>,
    pub asks: Vec<(TickPrice, LotQty)>,
}

impl ProjectedBook {
    /// Quantize outward for a caller-supplied instrument. Combine adjacent equal ticks.
    pub fn tick_lot(&self, precision: &InstrumentPrecision) -> Result<TickBook, ClmmError> {
        precision.validate().map_err(|_| ClmmError::Precision)?;
        let side = |levels: &[BookLevel], mode| {
            let mut result: Vec<(TickPrice, LotQty)> = Vec::new();
            for level in levels {
                let price = precision
                    .quantize_price(level.price.0, mode)
                    .map_err(|_| ClmmError::Precision)?;
                let lots = precision
                    .quantize_qty(level.quantity.0, RoundingMode::Floor)
                    .map_err(|_| ClmmError::Precision)?;
                if price <= TickPrice::ZERO || level.quantity.0 <= Decimal::ZERO {
                    return Err(ClmmError::Precision);
                }
                if lots == LotQty::ZERO {
                    continue;
                }
                if let Some((_, qty)) = result.last_mut().filter(|(tick, _)| *tick == price) {
                    *qty = qty.checked_add(lots).ok_or(ClmmError::Arithmetic)?;
                } else {
                    result.push((price, lots));
                }
            }
            Ok(result)
        };
        Ok(TickBook {
            bids: side(&self.bids, RoundingMode::Floor)?,
            asks: side(&self.asks, RoundingMode::Ceil)?,
        })
    }
}
