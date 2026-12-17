//! Clean-room, chain-agnostic pure-Rust EVM RPC, finality, reorg, backfill, and
//! windowed state self-check feed (`hft-evm-chain-feed`).
//!
//! Strictly built on Monday's already-patched `alloy-primitives` + `alloy-sol-types`,
//! workspace `reqwest 0.12`, and `tokio-tungstenite 0.26` with zero `alloy-provider`,
//! `alloy-consensus`, `alloy-contract`, or `alloy-network` dependencies (`RUSTSEC-2026-0387`).

#![forbid(unsafe_code)]

pub mod backfill;
pub mod polymarket;
pub mod profile;
pub mod reorg;
pub mod rpc;
mod rpc_codec;
mod rpc_ws;
pub mod self_check;
pub mod speculative;
pub mod startup_verify;
pub mod types;

pub use backfill::{
    AtomicFileBackfillSink, BackfillBatch, BackfillCommitSink, BlockBackfillCoordinator,
    InMemoryBackfillSink, PromotedBatchSummary, VerifiedBackfillBlock,
};
pub use profile::{
    BlockTag, ChainFinalityPreset, ChainFinalityProfile, CHAIN_ID_ARBITRUM_L2, CHAIN_ID_BASE_L2,
    CHAIN_ID_BSC, CHAIN_ID_ETH_L1, CHAIN_ID_POLYGON_POS, DEFAULT_BLOOM_RETRY_INTERVAL_MS,
    DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS, DEFAULT_STATE_LAG_BACKOFF_MS,
};
pub use reorg::{ReorgCheckOutcome, ReorgRingBuffer, TrackedBlockEntry};
pub use rpc::{
    eth_get_logs_chunked, retry_on_state_lag, EvmRpcTransport, HttpEvmRpcClient,
    HttpEvmRpcClientConfig,
};
#[cfg(feature = "engine-bridge")]
pub use self_check::{
    apply_onchain_fault_to_engine, apply_onchain_fault_to_feed_validity,
    clear_onchain_fault_on_engine, clear_onchain_fault_on_feed_validity,
};
pub use self_check::{ExpectedOnchainState, StateCheckOutcome, WindowStateVerifier};
pub use speculative::SpeculativeHeadProcessor;
pub use startup_verify::{
    decode_erc20_decimals, decode_erc20_symbol, encode_erc20_decimals_call,
    encode_erc20_symbol_call, verify_evm_contract_startup, EvmContractStartupSpec,
    ExpectedErc20Spec, VerifiedEvmContract, MAX_ERC20_DECIMALS,
};
pub use types::{
    combine_receipt_blooms, compute_logs_bloom, compute_logs_digest, compute_receipts_log_digest,
    format_hex_u64, parse_hex_u64, BatchRpcRequest, BatchRpcResponse, ChainFeedEvent,
    EvmBlockHeader, EvmFeedError, EvmLog, EvmTransactionReceipt, LogFilter, OnchainFeedFault,
    OnchainFeedMetricsAtomic,
};
