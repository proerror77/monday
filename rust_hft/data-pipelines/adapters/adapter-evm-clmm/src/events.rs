#![forbid(unsafe_code)]
use crate::{
    abi::{v3, v4},
    Error,
};
use alloy_primitives::{aliases::I24, U256};
use alloy_sol_types::SolEvent;
use hft_clmm_book::{ClmmError, ClmmPoolState, PoolSpec, PoolUpdate};
use hft_evm_chain_feed::{EvmLog, EvmTransactionReceipt};
use std::cmp::Ordering;

fn event<E: SolEvent>(log: &EvmLog) -> Result<E, Error> {
    let value = E::decode_raw_log_validate(log.topics.iter().copied(), &log.data)
        .map_err(|_| Error::Invalid("event ABI"))?;
    let canonical = value.encode_log_data();
    if canonical.topics() != log.topics || canonical.data != log.data {
        return Err(Error::Invalid("noncanonical event"));
    }
    Ok(value)
}

fn modify(lower: I24, upper: I24, delta: i128) -> PoolUpdate {
    PoolUpdate::Modify {
        lower: lower.as_i32(),
        upper: upper.as_i32(),
        delta,
    }
}

fn apply(spec: PoolSpec, pool: &mut Option<ClmmPoolState>, log: &EvmLog) -> Result<(), Error> {
    if log.removed || log.address != spec.emitter() {
        return Err(Error::Invalid("removed log or wrong emitter"));
    }
    let Some(&topic) = log.topics.first() else {
        return Ok(());
    };
    let mut initialize = |price, tick| {
        if pool.is_some() {
            return Err(Error::Invalid("duplicate initialization"));
        }
        *pool = Some(ClmmPoolState::initialized_at(
            spec,
            price,
            tick,
            log.block_number,
            log.log_index,
        )?);
        Ok(())
    };
    let update = match spec {
        PoolSpec::V3(_) => match topic {
            v3::Initialize::SIGNATURE_HASH => {
                let e = event::<v3::Initialize>(log)?;
                return initialize(U256::from(e.sqrtPriceX96), e.tick.as_i32());
            }
            v3::Mint::SIGNATURE_HASH => {
                let e = event::<v3::Mint>(log)?;
                modify(
                    e.tickLower,
                    e.tickUpper,
                    i128::try_from(e.amount).map_err(|_| ClmmError::Liquidity)?,
                )
            }
            v3::Burn::SIGNATURE_HASH => {
                let e = event::<v3::Burn>(log)?;
                modify(
                    e.tickLower,
                    e.tickUpper,
                    -i128::try_from(e.amount).map_err(|_| ClmmError::Liquidity)?,
                )
            }
            v3::Swap::SIGNATURE_HASH => {
                let e = event::<v3::Swap>(log)?;
                PoolUpdate::Swap {
                    sqrt_price_x96: U256::from(e.sqrtPriceX96),
                    liquidity: e.liquidity,
                    tick: e.tick.as_i32(),
                }
            }
            _ => return Ok(()),
        },
        PoolSpec::V4 { key, .. } => {
            if log.topics.get(1) != Some(&key.pool_id()?) {
                return Err(Error::Invalid("foreign pool id"));
            }
            match topic {
                v4::Initialize::SIGNATURE_HASH => {
                    let e = event::<v4::Initialize>(log)?;
                    if !e.hooks.is_zero() {
                        return Err(ClmmError::NonZeroHooksUnsupported.into());
                    }
                    if e.currency0 != key.currency0
                        || e.currency1 != key.currency1
                        || e.fee.to::<u32>() != key.fee
                        || e.tickSpacing.as_i32() != key.tick_spacing
                    {
                        return Err(Error::Invalid("initialize key mismatch"));
                    }
                    return initialize(U256::from(e.sqrtPriceX96), e.tick.as_i32());
                }
                v4::ModifyLiquidity::SIGNATURE_HASH => {
                    let e = event::<v4::ModifyLiquidity>(log)?;
                    modify(
                        e.tickLower,
                        e.tickUpper,
                        i128::try_from(e.liquidityDelta).map_err(|_| ClmmError::Liquidity)?,
                    )
                }
                v4::ProtocolFeeUpdated::SIGNATURE_HASH => PoolUpdate::ProtocolFee(
                    event::<v4::ProtocolFeeUpdated>(log)?
                        .protocolFee
                        .to::<u32>(),
                ),
                v4::Swap::SIGNATURE_HASH => {
                    let e = event::<v4::Swap>(log)?;
                    let state = pool.as_ref().ok_or(Error::Invalid("missing initialize"))?;
                    // v4 reports the caller's balance delta. Either nonzero
                    // token identifies direction, even when the other rounds to zero.
                    let direction = match (e.amount0, e.amount1) {
                        (0, 0) => U256::from(e.sqrtPriceX96).cmp(&state.sqrt_price_x96()),
                        (a, b) if a <= 0 && b >= 0 => Ordering::Less,
                        (a, b) if a >= 0 && b <= 0 => Ordering::Greater,
                        _ => return Err(Error::Invalid("inconsistent swap amounts")),
                    };
                    let fee = e.fee.to::<u32>();
                    let valid = match direction {
                        Ordering::Less => fee == state.swap_fee(true),
                        Ordering::Greater => fee == state.swap_fee(false),
                        Ordering::Equal => {
                            fee == state.swap_fee(true) || fee == state.swap_fee(false)
                        }
                    };
                    if !valid {
                        return Err(Error::Invalid("swap fee mismatch"));
                    }
                    PoolUpdate::Swap {
                        sqrt_price_x96: U256::from(e.sqrtPriceX96),
                        liquidity: e.liquidity,
                        tick: e.tick.as_i32(),
                    }
                }
                _ => return Ok(()),
            }
        }
    };
    let state = pool.as_mut().ok_or(Error::Invalid("missing initialize"))?;
    state.apply_log(log.block_number, log.log_index, update)?;
    Ok(())
}

/// Only called on feed-verified receipts. A block can include other pools and emitters.
pub(super) fn replay(
    spec: PoolSpec,
    pool: &mut Option<ClmmPoolState>,
    receipts: &[EvmTransactionReceipt],
) -> Result<(), Error> {
    let id = match spec {
        PoolSpec::V4 { key, .. } => Some(key.pool_id()?),
        _ => None,
    };
    let mut ordered: Vec<_> = receipts.iter().collect();
    ordered.sort_unstable_by_key(|r| r.transaction_index);
    for receipt in ordered {
        if !receipt.status && !receipt.logs.is_empty() {
            return Err(Error::Invalid("logs on failed transaction"));
        }
        for log in &receipt.logs {
            if log.address != spec.emitter() {
                continue;
            }
            if let Some(id) = id {
                if log.topics.get(1).is_some_and(|actual| *actual != id) {
                    continue;
                }
                if !matches!(
                    log.topics.first().copied(),
                    Some(
                        v4::Initialize::SIGNATURE_HASH
                            | v4::ModifyLiquidity::SIGNATURE_HASH
                            | v4::Swap::SIGNATURE_HASH
                            | v4::ProtocolFeeUpdated::SIGNATURE_HASH
                    )
                ) {
                    continue;
                }
            }
            apply(spec, pool, log)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::config;
    use alloy_primitives::{
        aliases::{U160, U24},
        Address, B256,
    };
    use hft_clmm_book::{get_sqrt_ratio_at_tick, Q96};

    #[test]
    fn v4_zero_amount_swaps_use_price_direction_or_either_fee_at_rest() {
        let spec = config(true, 1).spec;
        let PoolSpec::V4 { key, .. } = spec else {
            unreachable!()
        };
        let mut initial = ClmmPoolState::initialized_at(spec, Q96, 0, 100, 0).unwrap();
        initial
            .apply_log(100, 1, PoolUpdate::ProtocolFee(1000 | (500 << 12)))
            .unwrap();
        let left = initial.swap_fee(true);
        let right = initial.swap_fee(false);
        assert_ne!(left, right);
        for (tick, amount0, amount1, fee, accepted) in [
            (-1, 0, 0, left, true),
            (-1, 0, 0, right, false),
            (1, 0, 0, right, true),
            (1, 0, 0, left, false),
            (0, 0, 0, left, true),
            (0, 0, 0, right, true),
            (0, 0, 0, 0, false),
            (0, 0, 1, left, true),
            (0, 0, 1, right, false),
            (0, 0, -1, right, true),
            (0, -1, 0, left, true),
        ] {
            let e = v4::Swap {
                id: key.pool_id().unwrap(),
                sender: Address::repeat_byte(1),
                amount0,
                amount1,
                sqrtPriceX96: U160::from(get_sqrt_ratio_at_tick(tick).unwrap()),
                tick: I24::try_from(tick).unwrap(),
                liquidity: 0,
                fee: U24::from(fee),
            }
            .encode_log_data();
            let log = EvmLog {
                address: spec.emitter(),
                topics: e.topics().to_vec(),
                data: e.data,
                block_number: 101,
                block_hash: B256::ZERO,
                transaction_hash: B256::ZERO,
                transaction_index: 0,
                log_index: 0,
                removed: false,
            };
            let mut pool = Some(initial.clone());
            let result = apply(spec, &mut pool, &log);
            if accepted {
                result.unwrap();
                assert_eq!(pool.unwrap().current_tick(), tick);
            } else {
                assert!(matches!(result, Err(Error::Invalid("swap fee mismatch"))));
                assert_eq!(pool.as_ref(), Some(&initial));
            }
        }
    }
}
