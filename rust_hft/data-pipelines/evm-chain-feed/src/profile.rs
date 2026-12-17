//! Standard EIP-155 EVM chain finality profiles and block tags.
//!
//! Generic, chain-agnostic profiles for Ethereum L1, Arbitrum L2, Base L2,
//! Polygon PoS, and custom EIP-155 chains (`chain_id >= 1`).

#![forbid(unsafe_code)]

use crate::types::{format_hex_u64, EvmFeedError};
use serde::{Deserialize, Serialize};

/// Default polling interval (25ms) while waiting for complete `eth_getBlockReceipts`.
pub const DEFAULT_BLOOM_RETRY_INTERVAL_MS: u64 = 25;

/// Default maximum `eth_getBlockReceipts` bloom-verification attempts (`12 × 25ms = 300ms`).
pub const DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS: usize = 12;

/// Default exponential state-lag retry schedule in milliseconds (`[1, 2, 4, 8, 16]s`).
pub const DEFAULT_STATE_LAG_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 16_000];

/// Standard EIP-155 chain IDs supported by built-in profiles.
pub const CHAIN_ID_ETH_L1: u64 = 1;
pub const CHAIN_ID_BSC: u64 = 56;
pub const CHAIN_ID_POLYGON_POS: u64 = 137;
pub const CHAIN_ID_BASE_L2: u64 = 8_453;
pub const CHAIN_ID_ARBITRUM_L2: u64 = 42_161;

/// EVM JSON-RPC block selector (`latest`, `safe`, `finalized`, or concrete hex block number).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockTag {
    Latest,
    Safe,
    Finalized,
    Number(u64),
}

impl BlockTag {
    /// Renders this selector into a standard JSON-RPC 2.0 block parameter string.
    pub fn to_rpc_param(self) -> String {
        match self {
            Self::Latest => "latest".to_string(),
            Self::Safe => "safe".to_string(),
            Self::Finalized => "finalized".to_string(),
            Self::Number(num) => format_hex_u64(num),
        }
    }
}

/// Named standard EVM finality profile presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainFinalityPreset {
    EthL1,
    Bsc,
    ArbitrumL2,
    BaseL2,
    PolygonPos,
}

impl ChainFinalityPreset {
    /// Constructs the corresponding [`ChainFinalityProfile`].
    pub fn into_profile(self) -> ChainFinalityProfile {
        match self {
            Self::EthL1 => ChainFinalityProfile::eth_l1(),
            Self::Bsc => ChainFinalityProfile::bsc(),
            Self::ArbitrumL2 => ChainFinalityProfile::arbitrum_l2(),
            Self::BaseL2 => ChainFinalityProfile::base_l2(),
            Self::PolygonPos => ChainFinalityProfile::polygon_pos(),
        }
    }
}

/// Chain-agnostic EVM finality, reorg-ring, bloom-retry, and state-lag configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainFinalityProfile {
    pub chain_id: u64,
    pub name: String,
    pub head_tag: BlockTag,
    pub canonical_tag: BlockTag,
    pub optional_secondary_canonical_tag: Option<BlockTag>,
    pub slot_duration_ms: u64,
    pub reorg_ring_capacity: usize,
    pub bloom_retry_interval_ms: u64,
    pub bloom_retry_max_attempts: usize,
    /// Optional confirmation-depth fallback (e.g. Polygon Bor when Heimdall milestone lags).
    pub confirmations_fallback: u64,
    /// Configurable retry backoff schedule in milliseconds for transient RPC state lag.
    pub state_lag_backoff_ms: Vec<u64>,
}

impl ChainFinalityProfile {
    /// Ethereum L1 (`chain_id = 1`, `Latest` -> `Finalized`, optional `Safe`, 12s slot, 64-block ring).
    pub fn eth_l1() -> Self {
        Self {
            chain_id: CHAIN_ID_ETH_L1,
            name: "ethereum-l1".to_string(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Finalized,
            optional_secondary_canonical_tag: Some(BlockTag::Safe),
            slot_duration_ms: 12_000,
            reorg_ring_capacity: 64,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 0,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    /// Arbitrum One L2 (`chain_id = 42161`, sequencer `Latest` -> `Safe`/`Finalized`, 4096-block ring
    /// covering ~17 min of 250ms L2 blocks to span L1 finality lag).
    pub fn arbitrum_l2() -> Self {
        Self {
            chain_id: CHAIN_ID_ARBITRUM_L2,
            name: "arbitrum-l2".to_string(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Safe,
            optional_secondary_canonical_tag: Some(BlockTag::Finalized),
            slot_duration_ms: 250,
            reorg_ring_capacity: 4_096,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 0,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    /// Base L2 (`chain_id = 8453`, sequencer `Latest` -> `Safe`/`Finalized`, 512-block ring
    /// covering ~17 min of 2s L2 blocks to span L1 finality lag).
    pub fn base_l2() -> Self {
        Self {
            chain_id: CHAIN_ID_BASE_L2,
            name: "base-l2".to_string(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Safe,
            optional_secondary_canonical_tag: Some(BlockTag::Finalized),
            slot_duration_ms: 2_000,
            reorg_ring_capacity: 512,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 0,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    /// Polygon PoS (`chain_id = 137`, Bor `Latest` -> Heimdall `Finalized` with 32-block fallback).
    pub fn polygon_pos() -> Self {
        Self {
            chain_id: CHAIN_ID_POLYGON_POS,
            name: "polygon-pos".to_string(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Finalized,
            optional_secondary_canonical_tag: Some(BlockTag::Safe),
            slot_duration_ms: 2_000,
            reorg_ring_capacity: 128,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 32,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    /// BNB Smart Chain (`chain_id = 56`, Parlia PoSA fast-finality `Latest` -> `Finalized`,
    /// 750ms slot post-Maxwell, 256-block ring, 15-block confirmation fallback).
    pub fn bsc() -> Self {
        Self {
            chain_id: CHAIN_ID_BSC,
            name: "bsc-mainnet".to_string(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Finalized,
            optional_secondary_canonical_tag: Some(BlockTag::Safe),
            slot_duration_ms: 750,
            reorg_ring_capacity: 256,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 15,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        }
    }

    /// Custom profile builder for any EIP-155 chain (`chain_id >= 1`).
    pub fn custom(chain_id: u64, name: impl Into<String>) -> Result<Self, EvmFeedError> {
        let profile = Self {
            chain_id,
            name: name.into(),
            head_tag: BlockTag::Latest,
            canonical_tag: BlockTag::Finalized,
            optional_secondary_canonical_tag: Some(BlockTag::Safe),
            slot_duration_ms: 2_000,
            reorg_ring_capacity: 64,
            bloom_retry_interval_ms: DEFAULT_BLOOM_RETRY_INTERVAL_MS,
            bloom_retry_max_attempts: DEFAULT_BLOOM_RETRY_MAX_ATTEMPTS,
            confirmations_fallback: 0,
            state_lag_backoff_ms: DEFAULT_STATE_LAG_BACKOFF_MS.to_vec(),
        };
        profile.validate()?;
        Ok(profile)
    }

    pub fn with_canonical_tag(mut self, tag: BlockTag) -> Self {
        self.canonical_tag = tag;
        self
    }

    pub fn with_slot_duration_ms(mut self, slot_duration_ms: u64) -> Self {
        self.slot_duration_ms = slot_duration_ms;
        self
    }

    pub fn with_reorg_ring_capacity(mut self, capacity: usize) -> Self {
        self.reorg_ring_capacity = capacity;
        self
    }

    pub fn with_bloom_retry(mut self, interval_ms: u64, max_attempts: usize) -> Self {
        self.bloom_retry_interval_ms = interval_ms;
        self.bloom_retry_max_attempts = max_attempts;
        self
    }

    pub fn with_confirmations_fallback(mut self, confirmations: u64) -> Self {
        self.confirmations_fallback = confirmations;
        self
    }

    pub fn with_state_lag_backoff_ms(mut self, schedule_ms: Vec<u64>) -> Self {
        self.state_lag_backoff_ms = schedule_ms;
        self
    }

    /// Validates all fail-closed invariants on this finality profile.
    pub fn validate(&self) -> Result<(), EvmFeedError> {
        if self.chain_id < 1 {
            return Err(EvmFeedError::InvalidConfig(
                "EIP-155 chain_id must be >= 1".to_string(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(EvmFeedError::InvalidConfig(
                "chain profile name cannot be empty".to_string(),
            ));
        }
        if self.reorg_ring_capacity == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "reorg_ring_capacity must be >= 1".to_string(),
            ));
        }
        if self.bloom_retry_max_attempts == 0 {
            return Err(EvmFeedError::InvalidConfig(
                "bloom_retry_max_attempts must be >= 1".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bsc_profile_matches_chain_56_finality_defaults() {
        let profile = ChainFinalityPreset::Bsc.into_profile();
        profile.validate().expect("bsc profile valid");
        assert_eq!(profile.chain_id, CHAIN_ID_BSC);
        assert_eq!(profile.name, "bsc-mainnet");
        assert_eq!(profile.slot_duration_ms, 750);
        assert_eq!(profile.reorg_ring_capacity, 256);
        assert_eq!(profile.confirmations_fallback, 15);
    }
}
