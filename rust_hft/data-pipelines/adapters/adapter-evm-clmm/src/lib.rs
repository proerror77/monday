//! Opt-in read-only pool monitor. Begin with a verified replay from Initialize.
#![forbid(unsafe_code)]
#![cfg(feature = "evm-clmm")]

pub mod abi;
mod events;
mod monitor;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
pub mod support;
mod window;
use abi::{v3, v4};
use alloy_primitives::{
    aliases::{I24, U24},
    Address, B256,
};
use alloy_sol_types::{SolCall, SolValue};
use hft_clmm_book::{ClmmError, PoolSpec};
use hft_evm_chain_feed::*;
pub use monitor::ClmmMonitor;
use std::{collections::BTreeMap, sync::Arc};
pub use window::ClmmExpectedState;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Pool(#[from] ClmmError),
    #[error(transparent)]
    Feed(#[from] EvmFeedError),
    #[error("CLMM verification failed: {0}")]
    Invalid(&'static str),
    #[error("CLMM window drift: {0}")]
    Drift(String),
    #[error("chain fault: {0:?}")]
    Fault(OnchainFeedFault),
}

pub fn chain_profile(chain_id: u64) -> Result<ChainFinalityProfile, Error> {
    match chain_id {
        // Keep the finalized anchor, up to 95 blocks of normal lag and catch-up headroom.
        1 => Ok(ChainFinalityProfile::eth_l1().with_reorg_ring_capacity(256)),
        42161 => Ok(ChainFinalityProfile::arbitrum_l2()),
        8453 => Ok(ChainFinalityProfile::base_l2()),
        _ => Err(Error::Invalid("unsupported network")),
    }
}

pub struct Startup {
    pub spec: PoolSpec,
    /// Address allowlist for this chain. Values optionally pin deployed code hashes.
    pub contracts: BTreeMap<Address, Option<B256>>,
    pub initialize_block: u64,
    /// Use a dedicated venue and symbol scope for this pool's engine latch.
    pub instrument: hft_core::VenueSymbol,
}

fn call(to: Address, block: BlockTag, data: impl SolCall) -> BatchRpcRequest {
    BatchRpcRequest::EthCall {
        to,
        block,
        data: data.abi_encode().into(),
    }
}

pub async fn verify_clmm_pool_startup<T: EvmRpcTransport>(
    rpc: Arc<T>,
    config: Startup,
) -> Result<ClmmMonitor<T>, Error> {
    let spec = config.spec;
    spec.validate()?;
    let profile = chain_profile(spec.chain_id())?;
    if config.instrument.symbol.as_str().trim().is_empty() {
        return Err(Error::Invalid("empty symbol"));
    }
    let target = spec.emitter();
    let mut targets = vec![target];
    if let PoolSpec::V4 { state_view, .. } = spec {
        targets.push(state_view)
    }
    for address in targets {
        let hash = config
            .contracts
            .get(&address)
            .ok_or(EvmFeedError::ContractNotAllowlisted(address))?;
        verify_evm_contract_startup(
            rpc.as_ref(),
            &EvmContractStartupSpec {
                expected_chain_id: spec.chain_id(),
                allowed_contracts: config.contracts.keys().copied().collect(),
                contract_address: address,
                expected_code_hash: *hash,
                expected_erc20: None,
            },
        )
        .await?;
    }
    let block = BlockTag::Number(rpc.eth_block_number().await?);
    let mut calls = vec![];
    let mut expected = vec![];
    match spec {
        PoolSpec::V3(s) => {
            calls.extend([
                call(target, block, v3::token0Call {}),
                call(target, block, v3::token1Call {}),
                call(target, block, v3::feeCall {}),
                call(target, block, v3::tickSpacingCall {}),
            ]);
            expected.extend([
                s.token0.abi_encode(),
                s.token1.abi_encode(),
                U24::from(s.fee_pips).abi_encode(),
                I24::try_from(s.tick_spacing)
                    .map_err(|_| ClmmError::InvalidTick)?
                    .abi_encode(),
            ]);
        }
        PoolSpec::V4 { state_view, .. } => {
            calls.push(call(state_view, block, v4::poolManagerCall {}));
            expected.push(target.abi_encode());
        }
    }
    for (to, decimals) in spec.tokens() {
        if !to.is_zero() {
            calls.push(BatchRpcRequest::EthCall {
                to,
                block,
                data: encode_erc20_decimals_call(),
            });
            expected.push(u32::from(decimals).abi_encode());
        }
    }
    let actual = rpc.batch_state_queries(&calls).await?;
    if actual.len() != expected.len()
        || !actual.iter().zip(expected).all(
            |(response, bytes)| matches!(response,BatchRpcResponse::Bytes(b) if b.as_ref()==bytes),
        )
    {
        return Err(Error::Invalid("pool metadata or token decimals"));
    }
    ClmmMonitor::new(rpc, profile, config)
}
