//! Fail-closed on-chain startup contract verification (`verify_evm_contract_startup`).
//!
//! Verifies EIP-155 `eth_chainId`, explicit per-chain allowlist membership, non-empty
//! `eth_getCode` bytecode, optional pinned `keccak256` `code_hash`, and optional ERC-20
//! `decimals()` (`<= 36`, zero silent fallback) + `symbol()` (both ABI `string` and legacy
//! `bytes32` encodings such as `MKR` / `USDT`).

#![forbid(unsafe_code)]

use crate::profile::BlockTag;
use crate::rpc::EvmRpcTransport;
use crate::types::EvmFeedError;
use alloy_primitives::{keccak256, Address, Bytes, B256};
use alloy_sol_types::{sol, SolCall};

/// Hard ceiling for ERC-20 `decimals()` per Monday precision invariants.
pub const MAX_ERC20_DECIMALS: u8 = 36;

sol! {
    function decimals() external view returns (uint8);
    function symbol() external view returns (string);
}

/// Expected ERC-20 metadata pinned in runtime configuration (zero silent fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedErc20Spec {
    pub expected_decimals: u8,
    pub expected_symbol: Option<String>,
}

/// Startup contract verification specification passed to [`verify_evm_contract_startup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmContractStartupSpec {
    pub expected_chain_id: u64,
    pub allowed_contracts: Vec<Address>,
    pub contract_address: Address,
    pub expected_code_hash: Option<B256>,
    pub expected_erc20: Option<ExpectedErc20Spec>,
}

/// Read-back proof returned after all startup contract checks succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedEvmContract {
    pub chain_id: u64,
    pub address: Address,
    pub code_hash: B256,
    pub code_len: usize,
    pub decimals: Option<u8>,
    pub symbol: Option<String>,
}

/// Encodes the 4-byte calldata for ERC-20 `decimals()`.
pub fn encode_erc20_decimals_call() -> Bytes {
    Bytes::from(decimalsCall {}.abi_encode())
}

/// Encodes the 4-byte calldata for ERC-20 `symbol()`.
pub fn encode_erc20_symbol_call() -> Bytes {
    Bytes::from(symbolCall {}.abi_encode())
}

/// Decodes ERC-20 `decimals()` ABI return data strictly (rejecting values `> MAX_ERC20_DECIMALS`
/// or non-32-byte words with non-zero upper bytes).
pub fn decode_erc20_decimals(raw: &[u8]) -> Result<u8, EvmFeedError> {
    if raw.len() != 32 {
        return Err(EvmFeedError::AbiDecode(format!(
            "ERC-20 decimals() returned {} bytes, expected 32",
            raw.len()
        )));
    }
    if raw[..31].iter().any(|&b| b != 0) {
        return Err(EvmFeedError::AbiDecode(
            "ERC-20 decimals() uint8 word has non-zero upper bytes".to_string(),
        ));
    }
    let decoded = decimalsCall::abi_decode_returns(raw).map_err(|err| {
        EvmFeedError::AbiDecode(format!("ERC-20 decimals() decode failed: {err}"))
    })?;
    if decoded > MAX_ERC20_DECIMALS {
        return Err(EvmFeedError::AbiDecode(format!(
            "ERC-20 decimals() value {decoded} exceeds MAX_ERC20_DECIMALS ({MAX_ERC20_DECIMALS})"
        )));
    }
    Ok(decoded)
}

/// Decodes ERC-20 `symbol()` return data supporting BOTH standard ABI dynamic `string`
/// AND legacy fixed 32-byte `bytes32` strings (e.g., `MKR`, `USDT`).
pub fn decode_erc20_symbol(raw: &[u8]) -> Result<String, EvmFeedError> {
    if raw.is_empty() {
        return Err(EvmFeedError::AbiDecode(
            "ERC-20 symbol() returned empty bytes".to_string(),
        ));
    }
    if raw.len() == 32 {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if end == 0 {
            return Err(EvmFeedError::AbiDecode(
                "ERC-20 bytes32 symbol() is all zero bytes".to_string(),
            ));
        }
        // Reject trailing non-zero garbage after a NUL terminator.
        if raw[end..].iter().any(|&b| b != 0) {
            return Err(EvmFeedError::AbiDecode(
                "ERC-20 bytes32 symbol() contains non-zero bytes after NUL".to_string(),
            ));
        }
        let text = std::str::from_utf8(&raw[..end]).map_err(|err| {
            EvmFeedError::AbiDecode(format!("ERC-20 bytes32 symbol() invalid UTF-8: {err}"))
        })?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(EvmFeedError::AbiDecode(
                "ERC-20 bytes32 symbol() is blank".to_string(),
            ));
        }
        return Ok(trimmed.to_string());
    }

    let decoded = symbolCall::abi_decode_returns(raw).map_err(|err| {
        EvmFeedError::AbiDecode(format!("ERC-20 symbol() ABI decode failed: {err}"))
    })?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        return Err(EvmFeedError::AbiDecode(
            "ERC-20 string symbol() is blank".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Fail-closed on-chain startup contract verifier.
pub async fn verify_evm_contract_startup<T: EvmRpcTransport + ?Sized>(
    transport: &T,
    spec: &EvmContractStartupSpec,
) -> Result<VerifiedEvmContract, EvmFeedError> {
    if spec.expected_chain_id < 1 {
        return Err(EvmFeedError::InvalidConfig(
            "expected_chain_id must be >= 1".to_string(),
        ));
    }
    let actual_chain_id = transport.eth_chain_id().await?;
    if actual_chain_id != spec.expected_chain_id {
        return Err(EvmFeedError::ChainIdMismatch {
            expected: spec.expected_chain_id,
            actual: actual_chain_id,
        });
    }

    if !spec.allowed_contracts.contains(&spec.contract_address) {
        return Err(EvmFeedError::ContractNotAllowlisted(spec.contract_address));
    }

    let code = transport
        .eth_get_code(spec.contract_address, BlockTag::Latest)
        .await?;
    if code.is_empty() {
        return Err(EvmFeedError::EmptyContractCode(spec.contract_address));
    }

    let code_hash = keccak256(code.as_ref());
    if let Some(expected_hash) = spec.expected_code_hash {
        if expected_hash != code_hash {
            return Err(EvmFeedError::CodeHashMismatch {
                address: spec.contract_address,
                expected: expected_hash,
                actual: code_hash,
            });
        }
    }

    let (decimals, symbol) = if let Some(ref erc20) = spec.expected_erc20 {
        if erc20.expected_decimals > MAX_ERC20_DECIMALS {
            return Err(EvmFeedError::InvalidErc20Decimals {
                address: spec.contract_address,
                expected: MAX_ERC20_DECIMALS,
                actual: u64::from(erc20.expected_decimals),
            });
        }
        let raw_dec = transport
            .eth_call(
                spec.contract_address,
                encode_erc20_decimals_call(),
                BlockTag::Latest,
            )
            .await?;
        let actual_decimals = decode_erc20_decimals(raw_dec.as_ref())?;
        if actual_decimals > MAX_ERC20_DECIMALS || actual_decimals != erc20.expected_decimals {
            return Err(EvmFeedError::InvalidErc20Decimals {
                address: spec.contract_address,
                expected: erc20.expected_decimals,
                actual: u64::from(actual_decimals),
            });
        }

        let raw_sym = transport
            .eth_call(
                spec.contract_address,
                encode_erc20_symbol_call(),
                BlockTag::Latest,
            )
            .await?;
        let actual_symbol = decode_erc20_symbol(raw_sym.as_ref()).map_err(|err| {
            EvmFeedError::InvalidErc20Symbol {
                address: spec.contract_address,
                reason: err.to_string(),
            }
        })?;
        if let Some(ref expected_symbol) = erc20.expected_symbol {
            if &actual_symbol != expected_symbol {
                return Err(EvmFeedError::InvalidErc20Symbol {
                    address: spec.contract_address,
                    reason: format!("expected symbol '{expected_symbol}', got '{actual_symbol}'"),
                });
            }
        }
        (Some(actual_decimals), Some(actual_symbol))
    } else {
        (None, None)
    };

    Ok(VerifiedEvmContract {
        chain_id: actual_chain_id,
        address: spec.contract_address,
        code_hash,
        code_len: code.len(),
        decimals,
        symbol,
    })
}
