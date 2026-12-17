//! Exact-integer local Uniswap V3 / PancakeSwap V3 CLMM swap quoting using `hft-clmm-book`.
//!
//! Tracks whether each swap is completely absorbed inside the single verified active tick band
//! (`within_active_tick_band == true`) or crosses a tick boundary (requiring pinned-block
//! `QuoterV2` verification before candidate promotion).

#![forbid(unsafe_code)]

use crate::config::PoolConfig;
use alloy_primitives::{Address, U256};
use hft_clmm_book::{
    compute_swap_step, get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio, ClmmError, MAX_SQRT_RATIO,
    MAX_TICK, MIN_SQRT_RATIO, MIN_TICK,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum QuoteError {
    #[error("pool has zero active liquidity")]
    ZeroLiquidity,
    #[error("invalid swap amount")]
    InvalidAmount,
    #[error("invalid pool sqrtPriceX96")]
    InvalidSqrtPrice,
    #[error("CLMM math error: {0}")]
    Clmm(#[from] ClmmError),
}

/// Live on-chain state of a single V3 CLMM pool at one pinned block height.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolLiveState {
    pub pool_id: String,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub spot_price_quote_per_base: f64,
}

/// Result of quoting one exact-input swap through a CLMM pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClmmQuote {
    pub pool_id: String,
    pub token_in: Address,
    pub token_out: Address,
    pub zero_for_one: bool,
    pub amount_in_raw: U256,
    pub amount_out_raw: U256,
    pub fee_paid_raw: U256,
    pub amount_in_human: f64,
    pub amount_out_human: f64,
    pub effective_price_quote_per_base: f64,
    pub sqrt_price_after: U256,
    pub ticks_crossed: i32,
    pub within_active_tick_band: bool,
    pub active_band_coverage_ratio: f64,
}

/// Converts a `U256` integer into `f64` without overflow across all 256 bits.
pub fn u256_to_f64(value: U256) -> f64 {
    let limbs = value.as_limbs();
    const POW2_64: f64 = 18_446_744_073_709_551_616.0;
    const POW2_128: f64 = POW2_64 * POW2_64;
    const POW2_192: f64 = POW2_128 * POW2_64;
    (limbs[0] as f64)
        + (limbs[1] as f64) * POW2_64
        + (limbs[2] as f64) * POW2_128
        + (limbs[3] as f64) * POW2_192
}

/// Converts a raw ERC-20 integer amount into floating-point human units.
pub fn raw_amount_to_f64(raw: U256, decimals: u8) -> f64 {
    u256_to_f64(raw) / 10_f64.powi(i32::from(decimals))
}

/// Converts a positive finite human amount into raw ERC-20 integer units (`U256`).
pub fn f64_to_raw_amount(human: f64, decimals: u8) -> Option<U256> {
    if !human.is_finite() || human <= 0.0 || decimals > 36 {
        return None;
    }
    let int_part = human.trunc();
    if int_part > (u128::MAX as f64) {
        return None;
    }
    let frac_part = (human - int_part).clamp(0.0, 1.0);
    let scale = U256::from(10u64).checked_pow(U256::from(decimals))?;
    let int_raw = U256::from(int_part as u128).checked_mul(scale)?;
    let frac_decimals = decimals.min(9);
    let frac_scale = 10u64.pow(u32::from(frac_decimals));
    let frac_units = (frac_part * (frac_scale as f64)).round() as u128;
    let rem_scale = U256::from(10u64).checked_pow(U256::from(decimals - frac_decimals))?;
    let frac_raw = U256::from(frac_units).checked_mul(rem_scale)?;
    let total = int_raw.checked_add(frac_raw)?;
    if total.is_zero() {
        None
    } else {
        Some(total)
    }
}

/// Computes `quote / base` spot price from `sqrtPriceX96` and pool token ordering.
pub fn spot_price_quote_per_base(pool: &PoolConfig, sqrt_price_x96: U256) -> Option<f64> {
    if sqrt_price_x96 < MIN_SQRT_RATIO || sqrt_price_x96 > MAX_SQRT_RATIO {
        return None;
    }
    const POW2_96: f64 = 79_228_162_514_264_337_593_543_950_336.0;
    let sqrt_ratio = u256_to_f64(sqrt_price_x96) / POW2_96;
    let dec_diff = i32::from(pool.token0_decimals) - i32::from(pool.token1_decimals);
    let price_token1_per_token0 = sqrt_ratio * sqrt_ratio * 10_f64.powi(dec_diff);
    if !price_token1_per_token0.is_finite() || price_token1_per_token0 <= 0.0 {
        return None;
    }
    let price = if pool.base_is_token0 {
        price_token1_per_token0
    } else {
        1.0 / price_token1_per_token0
    };
    if price.is_finite() && price > 0.0 {
        Some(price)
    } else {
        None
    }
}

/// Quotes an exact-input swap through `pool` at `state` using `hft-clmm-book` integer math.
pub fn quote_exact_input(
    pool: &PoolConfig,
    state: &PoolLiveState,
    zero_for_one: bool,
    amount_in_raw: U256,
) -> Result<ClmmQuote, QuoteError> {
    if state.liquidity == 0 {
        return Err(QuoteError::ZeroLiquidity);
    }
    if amount_in_raw.is_zero() {
        return Err(QuoteError::InvalidAmount);
    }
    if state.sqrt_price_x96 < MIN_SQRT_RATIO || state.sqrt_price_x96 > MAX_SQRT_RATIO {
        return Err(QuoteError::InvalidSqrtPrice);
    }

    let spacing = pool.tick_spacing.max(1);
    let lower_tick = state
        .tick
        .div_euclid(spacing)
        .saturating_mul(spacing)
        .clamp(MIN_TICK, MAX_TICK);
    let upper_tick = lower_tick.saturating_add(spacing).clamp(MIN_TICK, MAX_TICK);

    let (band_target, extreme_target) = if zero_for_one {
        (
            get_sqrt_ratio_at_tick(lower_tick)?.min(state.sqrt_price_x96),
            MIN_SQRT_RATIO,
        )
    } else {
        (
            get_sqrt_ratio_at_tick(upper_tick)?.max(state.sqrt_price_x96),
            MAX_SQRT_RATIO,
        )
    };

    let band_step = compute_swap_step(
        state.sqrt_price_x96,
        band_target,
        state.liquidity,
        amount_in_raw,
        pool.fee_pips,
    )?;

    let within_active_tick_band = band_step.sqrt_price_next != band_target;
    let (step, active_band_coverage_ratio) = if within_active_tick_band {
        (band_step, 1.0)
    } else {
        let unbounded = compute_swap_step(
            state.sqrt_price_x96,
            extreme_target,
            state.liquidity,
            amount_in_raw,
            pool.fee_pips,
        )?;
        let consumed_in_band = band_step.amount_in.saturating_add(band_step.fee_amount);
        let ratio = (u256_to_f64(consumed_in_band) / u256_to_f64(amount_in_raw)).clamp(0.0, 1.0);
        (unbounded, ratio)
    };

    if step.amount_out.is_zero() {
        return Err(QuoteError::ZeroLiquidity);
    }

    let next_tick = get_tick_at_sqrt_ratio(step.sqrt_price_next).unwrap_or(state.tick);
    let ticks_crossed = (next_tick - state.tick).abs();

    let (token_in, token_out, in_dec, out_dec) = if zero_for_one {
        (
            pool.token0,
            pool.token1,
            pool.token0_decimals,
            pool.token1_decimals,
        )
    } else {
        (
            pool.token1,
            pool.token0,
            pool.token1_decimals,
            pool.token0_decimals,
        )
    };

    let amount_in_human = raw_amount_to_f64(amount_in_raw, in_dec);
    let amount_out_human = raw_amount_to_f64(step.amount_out, out_dec);
    let buying_base =
        (pool.base_is_token0 && !zero_for_one) || (!pool.base_is_token0 && zero_for_one);
    let effective_price_quote_per_base = if buying_base {
        amount_in_human / amount_out_human
    } else {
        amount_out_human / amount_in_human
    };

    Ok(ClmmQuote {
        pool_id: pool.id.clone(),
        token_in,
        token_out,
        zero_for_one,
        amount_in_raw,
        amount_out_raw: step.amount_out,
        fee_paid_raw: step.fee_amount,
        amount_in_human,
        amount_out_human,
        effective_price_quote_per_base,
        sqrt_price_after: step.sqrt_price_next,
        ticks_crossed,
        within_active_tick_band,
        active_band_coverage_ratio,
    })
}

/// Quotes buying base asset with exact quote input (`quote_in_raw`).
pub fn quote_buy_base(
    pool: &PoolConfig,
    state: &PoolLiveState,
    quote_in_raw: U256,
) -> Result<ClmmQuote, QuoteError> {
    let zero_for_one = !pool.base_is_token0;
    quote_exact_input(pool, state, zero_for_one, quote_in_raw)
}

/// Quotes selling exact base input (`base_in_raw`) for quote output.
pub fn quote_sell_base(
    pool: &PoolConfig,
    state: &PoolLiveState,
    base_in_raw: U256,
) -> Result<ClmmQuote, QuoteError> {
    let zero_for_one = pool.base_is_token0;
    quote_exact_input(pool, state, zero_for_one, base_in_raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::bsc_default_pools;
    use hft_clmm_book::get_sqrt_ratio_at_tick;

    fn make_state(pool: &PoolConfig, tick: i32, liquidity: u128) -> PoolLiveState {
        let sqrt_price_x96 = get_sqrt_ratio_at_tick(tick).expect("valid tick");
        let spot = spot_price_quote_per_base(pool, sqrt_price_x96).expect("valid spot");
        PoolLiveState {
            pool_id: pool.id.clone(),
            sqrt_price_x96,
            tick,
            liquidity,
            spot_price_quote_per_base: spot,
        }
    }

    #[test]
    fn round_trip_on_single_pool_loses_at_least_two_fees() {
        let pools = bsc_default_pools();
        // WBNB/USDT 500 ppm (base_is_token0 = false, tick_spacing = 10)
        let pool = &pools[1];
        // tick ~ -60735 sits strictly inside [-60740, -60730] with deep liquidity.
        let state = make_state(pool, -60_735, 100_000_000_000_000_000_000_000_000u128);
        let usdt_in = f64_to_raw_amount(2_000.0, 18).expect("raw amount");
        let buy = quote_buy_base(pool, &state, usdt_in).expect("buy quote");
        assert!(buy.within_active_tick_band);
        assert!(buy.effective_price_quote_per_base > state.spot_price_quote_per_base);

        let sell = quote_sell_base(pool, &state, buy.amount_out_raw).expect("sell quote");
        assert!(sell.within_active_tick_band);
        let round_trip_bps = (sell.amount_out_human / 2_000.0 - 1.0) * 10_000.0;
        // Two 5-bps fees plus tiny price impact => round trip loses ~10.0 bps.
        assert!(
            round_trip_bps < -9.9 && round_trip_bps > -10.5,
            "unexpected round_trip_bps={round_trip_bps}"
        );
    }

    #[test]
    fn exact_lower_tick_boundary_moving_down_marks_crossed_band_fail_closed() {
        let pools = bsc_default_pools();
        // WBNB/USDT 100 ppm (tick_spacing = 1, base_is_token0 = false => buy_base is zero_for_one)
        let pool = &pools[0];
        let state = make_state(pool, -60_730, 5_000_000_000_000_000_000_000_000u128);
        let usdt_in = f64_to_raw_amount(500.0, 18).expect("raw amount");
        let buy = quote_buy_base(pool, &state, usdt_in).expect("buy quote");
        assert!(!buy.within_active_tick_band);
    }

    #[test]
    fn base_is_token0_eth_usdt_quote_direction_and_band_crossing() {
        let pools = bsc_default_pools();
        // ETH/USDT 100 ppm (base_is_token0 = true, tick_spacing = 1)
        let pool = pools
            .iter()
            .find(|p| p.id == "bsc:pancake_v3:eth-usdt:100")
            .expect("eth-usdt 100 pool");
        // tick ~ 72380 corresponds to ~1391 USDT per ETH
        let deep_state = make_state(pool, 72_380, 100_000_000_000_000_000_000_000u128);
        let usdt_in = f64_to_raw_amount(2_000.0, 18).expect("raw amount");
        let buy = quote_buy_base(pool, &deep_state, usdt_in).expect("buy quote");
        assert!(buy.amount_out_human > 1.0 && buy.amount_out_human < 2.0);
        assert!(buy.effective_price_quote_per_base > deep_state.spot_price_quote_per_base);

        // Thin liquidity must flag within_active_tick_band == false.
        let thin_state = make_state(pool, 72_380, 1_000_000_000_000_000_000u128);
        let thin_buy = quote_buy_base(pool, &thin_state, usdt_in).expect("thin buy");
        assert!(!thin_buy.within_active_tick_band);
        assert!(thin_buy.active_band_coverage_ratio < 0.05);
    }

    #[test]
    fn zero_liquidity_is_rejected() {
        let pools = bsc_default_pools();
        let pool = &pools[0];
        let state = make_state(pool, -60_735, 0);
        let usdt_in = f64_to_raw_amount(500.0, 18).expect("raw amount");
        let err = quote_buy_base(pool, &state, usdt_in).expect_err("must reject zero L");
        assert!(matches!(err, QuoteError::ZeroLiquidity));
    }

    #[test]
    fn raw_amount_round_trip_precision() {
        let raw = f64_to_raw_amount(1_234.567_89, 18).expect("raw");
        let back = raw_amount_to_f64(raw, 18);
        assert!((back - 1_234.567_89).abs() < 1e-6);
    }
}
