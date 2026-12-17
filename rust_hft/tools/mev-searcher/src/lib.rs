//! Pure-Rust read-only Shadow-mode EVM CLMM and CEX-DEX MEV Searcher (`hft-mev-searcher`).
//!
//! Strictly read-only: holds zero private keys, broadcasts zero transactions, and never imports
//! MDN Foundry or execution adapters (§7.3 hot-path air-gap). Uses `hft-evm-chain-feed` for
//! WebSocket `newHeads` tracking and `hft-clmm-book` exact-integer U256/U512 math for local
//! microsecond quoting across PancakeSwap V3 and Uniswap V3 pools on BSC (`eip155:56`).

#![forbid(unsafe_code)]

pub mod bsc_feed;
pub mod bundle;
pub mod clmm_quote;
pub mod config;
pub mod journal;
pub mod search;

/// Canonical cold-seam output schema read by the GCP MondayV3 sync bridge.
pub const SCHEMA_VERSION: &str = "monday.mev_search_rollup.v1";

/// Shadow-only safety flag embedded in every emitted candidate and rollup.
pub const RESEARCH_ONLY_SHADOW: bool = true;
