//! Opt-in Polygon PoS verifier for the pinned USDC.e exchanges.
//! Keep the attested wallet, RPC client and metrics together for the session.
//!
//! Call `verify_polymarket_polygon_startup` with a read-only transport. Both exchanges
//! require allowance and operator approval. An enabled adapter requires both checks too.
//! With `engine-bridge`, create one `PolygonMonitor` per venue gate and wallet.
//! Feed each head to `process_head` and periodically call `verify_canonical`.
//! At each boundary, project the ledger with `WalletBalances::from_ledger` and pass
//! active condition flags to `check_window`. Never derive expectations from RPC results.
//! Only `resync` can release this monitor's latch. Inspect the returned window outcome,
//! respect the hold interval and require a fresh market seed before trading.
//!
//! To retain evidence, pass closed market-tape bytes, normalized maker fills, explicit
//! event-to-condition mappings and contiguous decoded blocks to
//! `PolymarketPolygonTapeVerifier::record`. Match status applies only to that range.
//! A speculative match is provisional until canonical verification. Reconcile again
//! after a fork to append evidence for the replacement history.
#![forbid(unsafe_code)]

pub mod abi;
mod events;
#[cfg(feature = "engine-bridge")]
mod monitor;
mod state;
#[cfg(feature = "engine-bridge")]
mod tape;

pub use events::*;
#[cfg(feature = "engine-bridge")]
pub use monitor::*;
pub use state::*;
#[cfg(feature = "engine-bridge")]
pub use tape::*;

use crate::{
    profile::CHAIN_ID_POLYGON_POS as POLYGON, verify_evm_contract_startup, BatchRpcRequest,
    BatchRpcResponse, BlockTag, EvmContractStartupSpec, EvmFeedError, EvmRpcTransport,
    ExpectedErc20Spec, VerifiedEvmContract,
};
use abi::{Collateral, ConditionalTokens};
use alloy_primitives::{address, Address, B256, U256};
use alloy_sol_types::SolCall;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    pub address: Address,
    pub expected_code_hash: Option<B256>,
}

#[derive(Clone, Debug)]
pub struct PolymarketPolygonContracts {
    pub usdc_e: Contract,
    pub conditional_tokens: Contract,
    pub ctf_exchange: Contract,
    pub neg_risk_ctf_exchange: Contract,
    pub neg_risk_adapter: Contract,
}

impl Default for PolymarketPolygonContracts {
    fn default() -> Self {
        let contract = |address| Contract {
            address,
            expected_code_hash: None,
        };
        Self {
            usdc_e: contract(address!("2791Bca1f2de4661ED88A30C99A7a9449Aa84174")),
            conditional_tokens: contract(address!("4D97DCd97eC945f40cF65F87097ACe5EA0476045")),
            ctf_exchange: contract(address!("4bFb41d5B3570DeFd03C39a9A4D8dE6Bd8B8982E")),
            neg_risk_ctf_exchange: contract(address!("C5d563A36AE78145C45a50134d48A1215220f80a")),
            neg_risk_adapter: contract(address!("d91E80cF2E7be2e162c6513ceD06f1dD0dA35296")),
        }
    }
}

impl PolymarketPolygonContracts {
    fn roles(&self) -> [Contract; 5] {
        [
            self.usdc_e,
            self.conditional_tokens,
            self.ctf_exchange,
            self.neg_risk_ctf_exchange,
            self.neg_risk_adapter,
        ]
    }
    fn operators(&self, adapter: bool) -> impl Iterator<Item = Address> {
        self.exchanges()
            .into_iter()
            .chain(adapter.then_some(self.neg_risk_adapter.address))
    }

    fn exchanges(&self) -> [Address; 2] {
        [
            self.ctf_exchange.address,
            self.neg_risk_ctf_exchange.address,
        ]
    }
}

fn call(to: Address, data: impl SolCall, block: BlockTag) -> BatchRpcRequest {
    BatchRpcRequest::EthCall {
        to,
        data: data.abi_encode().into(),
        block,
    }
}

fn approval(owner: Address, operator: Address) -> ConditionalTokens::isApprovedForAllCall {
    ConditionalTokens::isApprovedForAllCall { owner, operator }
}

fn word(response: &BatchRpcResponse) -> Result<U256, String> {
    match response {
        BatchRpcResponse::Bytes(bytes) if bytes.len() == 32 => Ok(U256::from_be_slice(bytes)),
        _ => Err("expected one ABI word".into()),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WalletRequirements {
    pub wallet: Address,
    pub minimum_allowance: U256,
    pub neg_risk_adapter_enabled: bool,
}

/// Proof of startup bound to the transport that attested all five contracts.
pub struct PolygonStartup<T> {
    transport: Arc<T>,
    wallet: Address,
    neg_risk_adapter_enabled: bool,
    contracts: Vec<VerifiedEvmContract>,
}

impl<T> PolygonStartup<T> {
    pub fn contracts(&self) -> &[VerifiedEvmContract] {
        &self.contracts
    }
    pub fn wallet(&self) -> Address {
        self.wallet
    }
    pub fn neg_risk_adapter_enabled(&self) -> bool {
        self.neg_risk_adapter_enabled
    }
    pub fn transport(&self) -> &Arc<T> {
        &self.transport
    }
}

pub async fn verify_polymarket_polygon_startup<T: EvmRpcTransport>(
    transport: Arc<T>,
    manifest: &PolymarketPolygonContracts,
    requirements: WalletRequirements,
) -> Result<PolygonStartup<T>, EvmFeedError> {
    let owner = requirements.wallet;
    if owner.is_zero() || requirements.minimum_allowance.is_zero() {
        return Err(EvmFeedError::InvalidConfig(
            "nonzero wallet and allowance required".into(),
        ));
    }

    let mut contracts = Vec::new();
    // Bind each role separately. A permutation of two valid addresses must fail.
    for (configured, allowed) in manifest
        .roles()
        .into_iter()
        .zip(PolymarketPolygonContracts::default().roles())
    {
        let spec = EvmContractStartupSpec {
            expected_chain_id: POLYGON,
            allowed_contracts: vec![allowed.address],
            contract_address: configured.address,
            expected_code_hash: configured.expected_code_hash,
            expected_erc20: (configured == manifest.usdc_e).then_some(ExpectedErc20Spec {
                expected_decimals: 6,
                expected_symbol: None,
            }),
        };
        let proof = verify_evm_contract_startup(transport.as_ref(), &spec).await?;
        if let Some(symbol) = proof.symbol.as_deref() {
            if !matches!(symbol, "USDC" | "USDC.e") {
                return Err(EvmFeedError::InvalidErc20Symbol {
                    address: configured.address,
                    reason: "unexpected Polygon collateral".into(),
                });
            }
        }
        contracts.push(proof);
    }

    let tag = BlockTag::Number(transport.eth_block_number().await?);
    let spenders: Vec<_> = manifest
        .operators(requirements.neg_risk_adapter_enabled)
        .collect();
    let queries: Vec<_> = spenders
        .iter()
        .map(|&spender| {
            call(
                manifest.usdc_e.address,
                Collateral::allowanceCall { owner, spender },
                tag,
            )
        })
        .chain(spenders.iter().map(|&operator| {
            call(
                manifest.conditional_tokens.address,
                approval(owner, operator),
                tag,
            )
        }))
        .collect();
    let responses = transport.batch_state_queries(&queries).await?;
    if responses.len() != queries.len() {
        return Err(EvmFeedError::RpcProtocol(
            "incomplete wallet readiness batch".into(),
        ));
    }
    for (i, response) in responses.iter().enumerate() {
        let value = word(response).map_err(EvmFeedError::AbiDecode)?;
        if let Some(spender) = spenders.get(i) {
            if value < requirements.minimum_allowance {
                return Err(EvmFeedError::InvalidConfig(format!(
                    "insufficient allowance for {spender}"
                )));
            }
        } else if value != U256::ONE {
            return Err(EvmFeedError::InvalidConfig(format!(
                "missing approval for {}",
                spenders[i - spenders.len()]
            )));
        }
    }
    Ok(PolygonStartup {
        transport,
        wallet: owner,
        neg_risk_adapter_enabled: requirements.neg_risk_adapter_enabled,
        contracts,
    })
}
