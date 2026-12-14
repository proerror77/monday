//! Compare a read-only ledger projection to one pinned batch.
#![forbid(unsafe_code)]

use super::{
    abi::{Collateral, ConditionalTokens},
    approval, call, word, PolymarketPolygonContracts,
};
use crate::{BatchRpcRequest, BatchRpcResponse, BlockTag, ExpectedOnchainState};
use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::SolValue;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize)]
pub struct WalletBalances {
    pub usdc_e: U256,
    pub tokens: BTreeMap<U256, U256>,
}

#[cfg(feature = "engine-bridge")]
impl WalletBalances {
    /// Require a mapping for every open position. Reject fractional base units.
    pub fn from_ledger(
        ledger: &engine::AccountLedger,
        symbols: &BTreeMap<U256, hft_core::Symbol>,
    ) -> Result<Self, crate::EvmFeedError> {
        use crate::EvmFeedError::InvalidConfig;
        use hft_core::tick_lot::Decimal;
        fn units(value: Decimal) -> Result<U256, crate::EvmFeedError> {
            let normalized = value.normalize();
            let scale = 6u32
                .checked_sub(normalized.scale())
                .ok_or_else(|| InvalidConfig("fractional base unit".into()))?;
            let mantissa = u128::try_from(normalized.mantissa())
                .map_err(|_| InvalidConfig("negative wallet amount".into()))?;
            Ok(U256::from(mantissa) * U256::from(10u64.pow(scale)))
        }
        if ledger
            .account()
            .venue
            .is_some_and(|v| v != hft_core::VenueId::POLYMARKET)
        {
            return Err(InvalidConfig("wrong ledger venue".into()));
        }
        let mut seen = std::collections::HashSet::new();
        let mut tokens = BTreeMap::new();
        for (&id, symbol) in symbols {
            if id.is_zero() || !seen.insert(symbol) {
                return Err(InvalidConfig("invalid outcome mapping".into()));
            }
            let quantity = ledger
                .positions()
                .get(symbol)
                .map_or(Decimal::ZERO, |p| p.quantity);
            tokens.insert(id, units(quantity)?);
        }
        for (symbol, position) in ledger.positions() {
            if !position.quantity.is_zero() && !seen.contains(symbol) {
                return Err(crate::EvmFeedError::UnmappedPolymarketPosition {
                    symbol: symbol.clone(),
                    qty: position.quantity,
                });
            }
        }
        Ok(Self {
            usdc_e: units(ledger.account().cash_balance)?,
            tokens,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PolymarketExpectedState {
    pub wallet: Address,
    pub balances: WalletBalances,
    /// True means locally resolved. Both exchanges always require approval.
    pub resolved: BTreeMap<B256, bool>,
    pub tolerance: U256,
    /// The monitor also enforces the startup requirement and any retained fault requirement.
    pub neg_risk_adapter_enabled: bool,
    pub(super) alternate: Option<WalletBalances>,
}

#[derive(Debug, Serialize)]
struct Discrepancy {
    field: String,
    expected: String,
    actual: String,
}

impl PolymarketExpectedState {
    pub fn new(wallet: Address, balances: WalletBalances, resolved: BTreeMap<B256, bool>) -> Self {
        Self {
            wallet,
            balances,
            resolved,
            tolerance: U256::ZERO,
            neg_risk_adapter_enabled: false,
            alternate: None,
        }
    }

    fn compare_balances(
        &self,
        expected: &WalletBalances,
        actual: &WalletBalances,
    ) -> Vec<Discrepancy> {
        let mut differences = Vec::new();
        let mut compare = |field, local: U256, observed: U256| {
            if local.abs_diff(observed) > self.tolerance {
                differences.push(Discrepancy {
                    field,
                    expected: local.to_string(),
                    actual: observed.to_string(),
                });
            }
        };
        compare("usdc_e".into(), expected.usdc_e, actual.usdc_e);
        for (token, amount) in &expected.tokens {
            compare(format!("ctf.{token}"), *amount, actual.tokens[token]);
        }
        differences
    }
}

impl ExpectedOnchainState for PolymarketExpectedState {
    fn queries(&self, block: BlockTag) -> Vec<BatchRpcRequest> {
        let contracts = PolymarketPolygonContracts::default();
        let owner = self.wallet;
        let ctf = contracts.conditional_tokens.address;
        let mut batch = vec![call(
            contracts.usdc_e.address,
            Collateral::balanceOfCall { owner },
            block,
        )];
        if !self.balances.tokens.is_empty() {
            batch.push(call(
                ctf,
                ConditionalTokens::balanceOfBatchCall {
                    owners: vec![owner; self.balances.tokens.len()],
                    ids: self.balances.tokens.keys().copied().collect(),
                },
                block,
            ));
        }
        batch.extend(
            contracts
                .operators(self.neg_risk_adapter_enabled)
                .map(|operator| call(ctf, approval(owner, operator), block)),
        );
        batch.extend(self.resolved.keys().map(|&condition| {
            call(
                ctf,
                ConditionalTokens::payoutDenominatorCall { condition },
                block,
            )
        }));
        batch
    }

    fn verify(&self, _: u64, responses: &[BatchRpcResponse]) -> Result<(), String> {
        if self.wallet.is_zero() || self.balances.tokens.contains_key(&U256::ZERO) {
            return Err("invalid wallet or outcome id".into());
        }
        let mut replies = responses.iter();
        let mut next = || {
            replies
                .next()
                .ok_or_else(|| "missing state response".to_owned())
        };
        let mut actual = WalletBalances {
            usdc_e: word(next()?)?,
            ..Default::default()
        };
        let count = self.balances.tokens.len();
        if count > 0 {
            let BatchRpcResponse::Bytes(raw) = next()? else {
                return Err("expected token balances".into());
            };
            if raw.len() != 64 + 32 * count
                || U256::from_be_slice(&raw[..32]) != U256::from(32)
                || U256::from_be_slice(&raw[32..64]) != U256::from(count)
            {
                return Err("noncanonical CTF batch offset or length".into());
            }
            let amounts = Vec::<U256>::abi_decode_validate(raw).map_err(|e| e.to_string())?;
            actual.tokens = self.balances.tokens.keys().copied().zip(amounts).collect();
        }
        let mut differences = self.compare_balances(&self.balances, &actual);
        // The entire pre-settlement vector must match. Never allow mixed old/new legs.
        if let Some(before) = &self.alternate {
            if before.tokens.keys().eq(actual.tokens.keys())
                && self.compare_balances(before, &actual).is_empty()
            {
                differences.clear();
            }
        }
        for operator in
            PolymarketPolygonContracts::default().operators(self.neg_risk_adapter_enabled)
        {
            let approved = word(next()?)?;
            if approved != U256::ONE {
                differences.push(Discrepancy {
                    field: format!("approval.{operator}"),
                    expected: "1".into(),
                    actual: approved.to_string(),
                });
            }
        }
        for (condition, resolved) in &self.resolved {
            let denominator = word(next()?)?;
            if *resolved == denominator.is_zero() {
                differences.push(Discrepancy {
                    field: format!("payoutDenominator.{condition}"),
                    expected: if *resolved { ">0" } else { "0" }.into(),
                    actual: denominator.to_string(),
                });
            }
        }
        if replies.next().is_some() {
            return Err("extra state response".into());
        }
        if differences.is_empty() {
            Ok(())
        } else {
            Err(serde_json::to_string(&differences).map_err(|e| e.to_string())?)
        }
    }
}
