//! Pool events and read-only call signatures. No generated contract clients.
#![forbid(unsafe_code)]
pub mod v3 {
    alloy_sol_types::sol! {
        event Initialize(uint160 sqrtPriceX96, int24 tick);
        event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick);
        event Mint(address sender, address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
        event Burn(address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function tickSpacing() external view returns (int24);
        function slot0() external view returns (uint160 price,int24 tick,uint16 index,uint16 cardinality,uint16 cardinalityNext,uint8 feeProtocol,bool unlocked);
        function liquidity() external view returns (uint128);
        function ticks(int24 tick) external view returns (uint128 gross,int128 net,uint256 growth0,uint256 growth1,int56 cumulative,uint160 secondsPerLiquidity,uint32 secondsOutside,bool initialized);
    }
}

pub mod v4 {
    alloy_sol_types::sol! {
        event Initialize(bytes32 indexed id, address indexed currency0, address indexed currency1, uint24 fee, int24 tickSpacing, address hooks, uint160 sqrtPriceX96, int24 tick);
        event ModifyLiquidity(bytes32 indexed id, address indexed sender, int24 tickLower, int24 tickUpper, int256 liquidityDelta, bytes32 salt);
        event Swap(bytes32 indexed id, address indexed sender, int128 amount0, int128 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee);
        event ProtocolFeeUpdated(bytes32 indexed id,uint24 protocolFee);
        function poolManager() external view returns (address);
        function getSlot0(bytes32 id) external view returns (uint160 price,int24 tick,uint24 protocolFee,uint24 lpFee);
        function getLiquidity(bytes32 id) external view returns (uint128);
        function getTickInfo(bytes32 id,int24 tick) external view returns (uint128 gross,int128 net,uint256 growth0,uint256 growth1);
    }
}
