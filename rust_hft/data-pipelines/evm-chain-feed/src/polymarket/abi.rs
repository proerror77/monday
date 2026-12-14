//! Read-only Polygon ABI. All amounts and asset IDs retain their entire 256-bit word.
#![forbid(unsafe_code)]

use alloy_primitives::U256;
use alloy_sol_types::sol;
use hft_core::tick_lot::Decimal;

sol! {
    interface Collateral {
        function balanceOf(address owner) external view returns (uint256);
        function allowance(address owner, address spender) external view returns (uint256);
    }
    interface ConditionalTokens {
        function balanceOf(address owner, uint256 id) external view returns (uint256);
        function balanceOfBatch(address[] owners, uint256[] ids) external view returns (uint256[]);
        function isApprovedForAll(address owner, address operator) external view returns (bool);
        function payoutDenominator(bytes32 condition) external view returns (uint256);
        function payoutNumerators(bytes32 condition, uint256 index) external view returns (uint256);
    }
    #[derive(Debug, PartialEq, Eq, serde::Serialize)]
    event ConditionResolution(bytes32 indexed condition_id, address indexed oracle,
        bytes32 indexed question_id, uint256 outcome_slot_count, uint256[] payout_numerators);
    #[derive(Debug, PartialEq, Eq, serde::Serialize)]
    event OrderFilled(bytes32 indexed order_hash, address indexed maker, address indexed taker,
        uint256 maker_asset_id, uint256 taker_asset_id, uint256 maker_amount_filled,
        uint256 taker_amount_filled, uint256 fee);
    #[derive(Debug, PartialEq, Eq, serde::Serialize)]
    event OrdersMatched(bytes32 indexed taker_order_hash, address indexed taker_order_maker,
        uint256 maker_asset_id, uint256 taker_asset_id, uint256 maker_amount_filled,
        uint256 taker_amount_filled);
    #[derive(Debug, PartialEq, Eq, serde::Serialize)]
    event TransferSingle(address indexed operator, address indexed from, address indexed to,
        uint256 id, uint256 value);
    #[derive(Debug, PartialEq, Eq, serde::Serialize)]
    event TransferBatch(address indexed operator, address indexed from, address indexed to,
        uint256[] ids, uint256[] values);
}

/// Return None on overflow. Never round or truncate a collateral balance.
pub fn usdc_decimal(units: U256) -> Option<Decimal> {
    Decimal::try_from_i128_with_scale(i128::try_from(units).ok()?, 6).ok()
}
