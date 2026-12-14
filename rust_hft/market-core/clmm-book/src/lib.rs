//! Read-only concentrated liquidity, in raw token units until L2 publication.
#![forbid(unsafe_code)]

mod math;
mod projection;
mod state;
pub use math::*;
pub use projection::*;
pub use state::*;

use alloy_primitives::{
    aliases::{I24, U24},
    keccak256, Address, B256,
};
use alloy_sol_types::SolValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClmmError {
    #[error("nonzero hooks change pool semantics")]
    NonZeroHooksUnsupported,
    #[error("dynamic fee or unsupported fee tier")]
    UnsupportedFee,
    #[error("invalid pool identity or precision")]
    InvalidPool,
    #[error("invalid tick or price")]
    InvalidTick,
    #[error("arithmetic overflow, underflow or zero denominator")]
    Arithmetic,
    #[error("stale or unordered log")]
    Stale,
    #[error("invalid liquidity update")]
    Liquidity,
    #[error("unrepresentable L2 depth")]
    Precision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClmmProtocol {
    UniswapV3,
    UniswapV4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniswapV3PoolSpec {
    pub chain_id: u64,
    pub pool_address: Address,
    pub token0: Address,
    pub token1: Address,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub fee_pips: u32,
    pub tick_spacing: i32,
    pub invert_pair: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniswapV4PoolKey {
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
    pub pool_manager: Address,
    pub invert_pair: bool,
}

impl UniswapV4PoolKey {
    pub fn validate(&self) -> Result<(), ClmmError> {
        if !self.hooks.is_zero() {
            return Err(ClmmError::NonZeroHooksUnsupported);
        }
        if self.fee >= FEE_DENOMINATOR {
            return Err(ClmmError::UnsupportedFee);
        }
        if self.currency0 >= self.currency1
            || self.pool_manager.is_zero()
            || !(1..=32767).contains(&self.tick_spacing)
        {
            return Err(ClmmError::InvalidPool);
        }
        Ok(())
    }

    pub fn pool_id(&self) -> Result<B256, ClmmError> {
        self.validate()?;
        let spacing = I24::try_from(self.tick_spacing).map_err(|_| ClmmError::InvalidTick)?;
        Ok(keccak256(
            (
                self.currency0,
                self.currency1,
                U24::from(self.fee),
                spacing,
                self.hooks,
            )
                .abi_encode(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolSpec {
    V3(UniswapV3PoolSpec),
    V4 {
        chain_id: u64,
        key: UniswapV4PoolKey,
        token0_decimals: u8,
        token1_decimals: u8,
        state_view: Address,
    },
}

impl PoolSpec {
    pub fn validate(&self) -> Result<(), ClmmError> {
        match *self {
            Self::V3(s) => {
                if s.fee_pips >= FEE_DENOMINATOR {
                    return Err(ClmmError::UnsupportedFee);
                }
                if s.token0.is_zero()
                    || s.token0 >= s.token1
                    || s.pool_address.is_zero()
                    || !(1..=32767).contains(&s.tick_spacing)
                {
                    return Err(ClmmError::InvalidPool);
                }
            }
            Self::V4 {
                key,
                state_view,
                token0_decimals,
                ..
            } => {
                key.validate()?;
                if state_view.is_zero()
                    || state_view == key.pool_manager
                    || (key.currency0.is_zero() && token0_decimals != 18)
                {
                    return Err(ClmmError::InvalidPool);
                }
            }
        }
        if self.chain_id() == 0 || self.tokens().iter().any(|(_, d)| *d > 36) {
            return Err(ClmmError::InvalidPool);
        }
        Ok(())
    }
    pub fn protocol(&self) -> ClmmProtocol {
        match self {
            Self::V3(_) => ClmmProtocol::UniswapV3,
            Self::V4 { .. } => ClmmProtocol::UniswapV4,
        }
    }
    pub fn chain_id(&self) -> u64 {
        match *self {
            Self::V3(s) => s.chain_id,
            Self::V4 { chain_id, .. } => chain_id,
        }
    }
    pub fn emitter(&self) -> Address {
        match *self {
            Self::V3(s) => s.pool_address,
            Self::V4 { key, .. } => key.pool_manager,
        }
    }
    pub fn tokens(&self) -> [(Address, u8); 2] {
        match *self {
            Self::V3(s) => [(s.token0, s.token0_decimals), (s.token1, s.token1_decimals)],
            Self::V4 {
                key,
                token0_decimals,
                token1_decimals,
                ..
            } => [
                (key.currency0, token0_decimals),
                (key.currency1, token1_decimals),
            ],
        }
    }
    pub fn spacing(&self) -> i32 {
        match *self {
            Self::V3(s) => s.tick_spacing,
            Self::V4 { key, .. } => key.tick_spacing,
        }
    }
    pub fn fee(&self) -> u32 {
        match *self {
            Self::V3(s) => s.fee_pips,
            Self::V4 { key, .. } => key.fee,
        }
    }
    pub fn inverted(&self) -> bool {
        match *self {
            Self::V3(s) => s.invert_pair,
            Self::V4 { key, .. } => key.invert_pair,
        }
    }
}
