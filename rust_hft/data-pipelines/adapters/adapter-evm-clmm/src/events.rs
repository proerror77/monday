#![forbid(unsafe_code)]
use crate::{
    abi::{v3, v4},
    Error,
};
use alloy_primitives::{aliases::I24, U256};
use alloy_sol_types::SolEvent;
use hft_clmm_book::{ClmmError, ClmmPoolState, PoolSpec, PoolUpdate};
use hft_evm_chain_feed::{EvmLog, EvmTransactionReceipt};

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
                    if e.fee.to::<u32>() != state.swap_fee(e.amount0 < 0) {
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
