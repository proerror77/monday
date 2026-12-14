//! Compare the nearest initialized boundaries on either side in the same numbered batch.
#![forbid(unsafe_code)]
use crate::{
    abi::{v3, v4},
    call, Error,
};
use alloy_primitives::{aliases::I24, U256};
use alloy_sol_types::SolCall;
use hft_clmm_book::{ClmmError, ClmmPoolState, PoolSpec, TickLiquidity};
use hft_evm_chain_feed::{BatchRpcRequest, BatchRpcResponse, BlockTag, ExpectedOnchainState};

pub struct ClmmExpectedState<'a> {
    pool: &'a ClmmPoolState,
    number: u64,
    queries: Vec<BatchRpcRequest>,
    ticks: Vec<TickLiquidity>,
}

impl<'a> ClmmExpectedState<'a> {
    pub fn new(pool: &'a ClmmPoolState, number: u64) -> Result<Self, Error> {
        if pool
            .last_block_number()
            .is_some_and(|height| height > number)
        {
            return Err(ClmmError::Stale.into());
        }
        let block = BlockTag::Number(number);
        let boundaries = [
            pool.next_initialized_tick(pool.current_tick(), true),
            pool.next_initialized_tick(pool.current_tick(), false),
        ];
        let mut ticks = Vec::new();
        let mut indices = Vec::new();
        for i in boundaries.into_iter().flatten() {
            indices.push(I24::try_from(i).map_err(|_| ClmmError::InvalidTick)?);
            ticks.push(pool.ticks()[&i]);
        }
        let mut queries = Vec::new();
        match pool.spec() {
            PoolSpec::V3(s) => {
                let to = s.pool_address;
                queries.push(call(to, block, v3::slot0Call {}));
                queries.push(call(to, block, v3::liquidityCall {}));
                queries.extend(
                    indices
                        .into_iter()
                        .map(|tick| call(to, block, v3::ticksCall { tick })),
                );
            }
            PoolSpec::V4 {
                state_view: to,
                key,
                ..
            } => {
                let id = key.pool_id()?;
                queries.push(call(to, block, v4::getSlot0Call { id }));
                queries.push(call(to, block, v4::getLiquidityCall { id }));
                queries.extend(
                    indices
                        .into_iter()
                        .map(|tick| call(to, block, v4::getTickInfoCall { id, tick })),
                );
            }
        }
        Ok(Self {
            pool,
            number,
            queries,
            ticks,
        })
    }
}

fn decode<C: SolCall>(r: &BatchRpcResponse) -> Result<C::Return, String> {
    let BatchRpcResponse::Bytes(raw) = r else {
        return Err("expected eth_call".into());
    };
    let value = C::abi_decode_returns_validate(raw).map_err(|e| e.to_string())?;
    if C::abi_encode_returns(&value) != raw.as_ref() {
        return Err("noncanonical state".into());
    }
    Ok(value)
}

impl ExpectedOnchainState for ClmmExpectedState<'_> {
    fn queries(&self, block: BlockTag) -> Vec<BatchRpcRequest> {
        self.queries
            .iter()
            .cloned()
            .map(|mut q| {
                if let BatchRpcRequest::EthCall { block: b, .. } = &mut q {
                    *b = block
                }
                q
            })
            .collect()
    }

    fn verify(&self, block_number: u64, responses: &[BatchRpcResponse]) -> Result<(), String> {
        if block_number != self.number || responses.len() != self.queries.len() {
            return Err("wrong window or batch length".into());
        }
        let pool = self.pool;
        let (price, tick, liquidity) = match pool.spec() {
            PoolSpec::V3(_) => {
                let s = decode::<v3::slot0Call>(&responses[0])?;
                if !s.unlocked {
                    return Err("pool locked".into());
                }
                (s.price, s.tick, decode::<v3::liquidityCall>(&responses[1])?)
            }
            PoolSpec::V4 { key, .. } => {
                let s = decode::<v4::getSlot0Call>(&responses[0])?;
                if s.lpFee.to::<u32>() != key.fee
                    || s.protocolFee.to::<u32>() != pool.protocol_fee()
                {
                    return Err("fee drift".into());
                }
                (
                    s.price,
                    s.tick,
                    decode::<v4::getLiquidityCall>(&responses[1])?,
                )
            }
        };
        if U256::from(price) != pool.sqrt_price_x96()
            || tick.as_i32() != pool.current_tick()
            || liquidity != pool.active_liquidity()
        {
            return Err("slot0 or active liquidity drift".into());
        }
        for (r, t) in responses[2..].iter().zip(&self.ticks) {
            let (gross, net) = match pool.spec() {
                PoolSpec::V3(_) => {
                    let info = decode::<v3::ticksCall>(r)?;
                    if !info.initialized {
                        return Err("boundary not initialized".into());
                    }
                    (info.gross, info.net)
                }
                PoolSpec::V4 { .. } => {
                    let info = decode::<v4::getTickInfoCall>(r)?;
                    (info.gross, info.net)
                }
            };
            if gross != t.liquidity_gross || net != t.liquidity_net {
                return Err("boundary liquidity drift".into());
            }
        }
        Ok(())
    }
}
