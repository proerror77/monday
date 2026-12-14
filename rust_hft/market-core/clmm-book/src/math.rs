#![forbid(unsafe_code)]
use crate::ClmmError::{self, Arithmetic, InvalidTick};
use alloy_primitives::{uint, U256, U512};

pub const MIN_TICK: i32 = -887272;
pub const MAX_TICK: i32 = 887272;
pub const MIN_SQRT_RATIO: U256 = uint!(4295128739_U256);
pub const MAX_SQRT_RATIO: U256 = uint!(1461446703485210103287273052203988822378723970342_U256);
pub const Q96: U256 = uint!(0x1000000000000000000000000_U256);
pub const FEE_DENOMINATOR: u32 = 1_000_000;

// Nearest integers to 2^128 / 1.0001^(2^i / 2).
const FACTORS: [u128; 20] = [
    0xfffcb933bd6fad37aa2d162d1a594001,
    0xfff97272373d413259a46990580e213a,
    0xfff2e50f5f656932ef12357cf3c7fdcc,
    0xffe5caca7e10e4e61c3624eaa0941cd0,
    0xffcb9843d60f6159c9db58835c926644,
    0xff973b41fa98c081472e6896dfb254c0,
    0xff2ea16466c96a3843ec78b326b52861,
    0xfe5dee046a99a2a811c461f1969c3053,
    0xfcbe86c7900a88aedcffc83b479aa3a4,
    0xf987a7253ac413176f2b074cf7815e54,
    0xf3392b0822b70005940c7a398e4b70f3,
    0xe7159475a2c29b7443b29c7fa6e889d9,
    0xd097f3bdfd2022b8845ad8f792aa5825,
    0xa9f746462d870fdf8a65dc1f90e061e5,
    0x70d8_69a1_56d2_a1b8_90bb_3df6_2baf_32f7,
    0x31be135f97d08fd981231505542fcfa6,
    0x9aa508b5b7a84e1c677de54f3e99bc9,
    0x5d6af8dedb81196699c329225ee604,
    0x2216e584f5fa1ea926041bedfe98,
    0x48a170391f7dc42444e8fa2,
];

pub fn get_sqrt_ratio_at_tick(tick: i32) -> Result<U256, ClmmError> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return Err(InvalidTick);
    }
    let mut ratio = U256::ONE << 128usize;
    for (i, factor) in FACTORS.iter().enumerate() {
        if tick.unsigned_abs() & (1 << i) != 0 {
            ratio = ratio.checked_mul(U256::from(*factor)).ok_or(Arithmetic)? >> 128usize;
        }
    }
    if tick > 0 {
        ratio = U256::MAX.checked_div(ratio).ok_or(Arithmetic)?;
    }
    Ok(ratio.div_ceil(U256::ONE << 32usize))
}

/// The upper endpoint is available for round trips only. Pool prices exclude it.
pub fn get_tick_at_sqrt_ratio(price: U256) -> Result<i32, ClmmError> {
    if !(MIN_SQRT_RATIO..=MAX_SQRT_RATIO).contains(&price) {
        return Err(InvalidTick);
    }
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK);
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if get_sqrt_ratio_at_tick(mid)? <= price {
            lo = mid
        } else {
            hi = mid - 1
        }
    }
    Ok(lo)
}

fn quotient(n: U512, d: U512, up: bool) -> Result<U256, ClmmError> {
    if d.is_zero() {
        return Err(Arithmetic);
    }
    let q = if up { n.div_ceil(d) } else { n / d };
    if q.bit_len() > 256 {
        return Err(Arithmetic);
    }
    Ok(q.to::<U256>())
}

pub fn mul_div(a: U256, b: U256, d: U256) -> Result<U256, ClmmError> {
    quotient(a.widening_mul(b), U512::from(d), false)
}
pub fn mul_div_rounding_up(a: U256, b: U256, d: U256) -> Result<U256, ClmmError> {
    quotient(a.widening_mul(b), U512::from(d), true)
}

fn bounds(a: U256, b: U256) -> Result<(U256, U256), ClmmError> {
    if a.min(b) < MIN_SQRT_RATIO || a.max(b) > MAX_SQRT_RATIO {
        return Err(InvalidTick);
    }
    Ok((a.min(b), a.max(b)))
}
pub fn get_amount0_delta(a: U256, b: U256, l: u128, round_up: bool) -> Result<U256, ClmmError> {
    let (lo, hi) = bounds(a, b)?;
    quotient(
        (U256::from(l) << 96usize).widening_mul(hi - lo),
        lo.widening_mul(hi),
        round_up,
    )
}
pub fn get_amount1_delta(a: U256, b: U256, l: u128, round_up: bool) -> Result<U256, ClmmError> {
    let (lo, hi) = bounds(a, b)?;
    quotient(
        U256::from(l).widening_mul(hi - lo),
        U512::from(Q96),
        round_up,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapStep {
    pub sqrt_price_next: U256,
    pub amount_in: U256,
    pub amount_out: U256,
    pub fee_amount: U256,
}

/// One exact-input step, capped at a tick boundary. Input excludes the reported fee.
pub fn compute_swap_step(
    current: U256,
    target: U256,
    l: u128,
    remaining: U256,
    fee_pips: u32,
) -> Result<SwapStep, ClmmError> {
    if fee_pips >= FEE_DENOMINATOR {
        return Err(ClmmError::UnsupportedFee);
    }
    let net = U256::from(FEE_DENOMINATOR - fee_pips);
    let available = mul_div(remaining, net, U256::from(FEE_DENOMINATOR))?;
    let down = target < current;
    let (input, output) = if down {
        (get_amount0_delta as Delta, get_amount1_delta as Delta)
    } else {
        (get_amount1_delta as Delta, get_amount0_delta as Delta)
    };
    let full = input(current, target, l, true)?;
    let next = if available >= full {
        target
    } else if down {
        let scaled = U256::from(l) << 96usize;
        // SqrtPriceMath switches formulas on either uint256 overflow. The
        // intermediate floor in the fallback is part of the on-chain result.
        match available
            .checked_mul(current)
            .and_then(|product| scaled.checked_add(product))
        {
            Some(denom) => mul_div_rounding_up(scaled, current, denom)?,
            None => scaled.div_ceil(
                (scaled / current)
                    .checked_add(available)
                    .ok_or(Arithmetic)?,
            ),
        }
    } else {
        current
            .checked_add(mul_div(available, Q96, U256::from(l))?)
            .ok_or(Arithmetic)?
    };
    let amount_in = input(current, next, l, true)?;
    let fee_amount = if next == target {
        mul_div_rounding_up(amount_in, U256::from(fee_pips), net)?
    } else {
        remaining.checked_sub(amount_in).ok_or(Arithmetic)?
    };
    Ok(SwapStep {
        sqrt_price_next: next,
        amount_in,
        amount_out: output(current, next, l, false)?,
        fee_amount,
    })
}
type Delta = fn(U256, U256, u128, bool) -> Result<U256, ClmmError>;
