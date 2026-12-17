//! Verified BSC (`eip155:56`) PancakeSwap V3 & Uniswap V3 CLMM pool registry and search parameters.

#![forbid(unsafe_code)]

use alloy_primitives::{address, Address};
use hft_evm_chain_feed::CHAIN_ID_BSC;
use serde::{Deserialize, Serialize};

pub const DEFAULT_BSC_HTTP_URL: &str = "https://bsc-rpc.publicnode.com";
pub const DEFAULT_BSC_WS_URL: &str = "wss://bsc-rpc.publicnode.com";
pub const DEFAULT_BINANCE_WS_URL: &str = "wss://stream.binance.com:9443/stream?streams=bnbusdt@bookTicker/bnbusdc@bookTicker/ethusdt@bookTicker/btcusdt@bookTicker/ethbnb@bookTicker";

pub const BSC_WBNB: Address = address!("bb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c");
pub const BSC_USDT: Address = address!("55d398326f99059fF775485246999027B3197955");
pub const BSC_USDC: Address = address!("8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d");
pub const BSC_ETH: Address = address!("2170Ed0880ac9A755fd29B2688956BD959F933F8");
pub const BSC_BTCB: Address = address!("7130d2A12B9BCbFAe4f2634d864A1Ee1Ce3Ead9c");

/// Verified BSC mainnet QuoterV2 addresses (on-chain verified bytecode & quoteExactInputSingle).
pub const BSC_PANCAKE_V3_QUOTER_V2: Address = address!("B048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997");
pub const BSC_UNISWAP_V3_QUOTER_V2: Address = address!("78D78E420Da98ad378D7799bE8f4AF69033EB077");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DexKind {
    PancakeSwapV3,
    UniswapV3,
}

impl DexKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PancakeSwapV3 => "pancakeswap_v3",
            Self::UniswapV3 => "uniswap_v3",
        }
    }

    pub fn quoter_v2_address(self) -> Address {
        match self {
            Self::PancakeSwapV3 => BSC_PANCAKE_V3_QUOTER_V2,
            Self::UniswapV3 => BSC_UNISWAP_V3_QUOTER_V2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolConfig {
    pub id: String,
    pub chain_id: u64,
    pub dex: DexKind,
    pub address: Address,
    /// Canonical pair identifier (e.g. `"WBNB/USDT"`).
    pub pair: String,
    /// Matching Binance Spot symbol for CEX-DEX comparison (e.g. `"BNBUSDT"`).
    pub binance_symbol: String,
    pub base_symbol: String,
    pub quote_symbol: String,
    pub token0: Address,
    pub token1: Address,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    /// True when `base_symbol` is `token0`; false when `base_symbol` is `token1`.
    pub base_is_token0: bool,
    /// Pool fee in parts per million (100 = 1 bps, 500 = 5 bps, 2500 = 25 bps, 3000 = 30 bps).
    pub fee_pips: u32,
    pub tick_spacing: i32,
}

impl PoolConfig {
    pub fn fee_bps(&self) -> f64 {
        f64::from(self.fee_pips) / 100.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchParams {
    pub chain_id: u64,
    pub principal_usd: f64,
    pub min_net_bps: f64,
    /// Conservative Binance taker fee assumption in bps (e.g. 7.5 or 10.0 bps).
    pub cex_fee_bps: f64,
    /// Additional slippage buffer on CEX leg in bps.
    pub cex_slippage_bps: f64,
    /// Estimated gas units for an atomic 2-leg DEX-DEX swap on BSC.
    pub gas_units_dex_dex: u64,
    /// Estimated gas units for a single DEX swap leg on BSC (CEX-DEX).
    pub gas_units_cex_dex: u64,
    /// Maximum tolerated Binance bookTicker staleness in milliseconds.
    pub max_cex_age_ms: u64,
    /// Maximum tolerated BSC block timestamp staleness in milliseconds.
    pub max_block_age_ms: u64,
    /// When true, candidates whose swap crosses out of the verified single active tick band
    /// must pass pinned-block `QuoterV2.quoteExactInputSingle` verification before promotion.
    pub verify_crossed_ticks: bool,
    /// Cap on candidate routes sent to `QuoterV2` verification per block (sorted by pre-filter net bps).
    pub max_quoter_checks_per_block: usize,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            chain_id: CHAIN_ID_BSC,
            principal_usd: 2_000.0,
            min_net_bps: 1.0,
            cex_fee_bps: 7.5,
            cex_slippage_bps: 1.0,
            gas_units_dex_dex: 210_000,
            gas_units_cex_dex: 135_000,
            max_cex_age_ms: 5_000,
            max_block_age_ms: 30_000,
            verify_crossed_ticks: true,
            max_quoter_checks_per_block: 6,
        }
    }
}

/// Verified BSC mainnet CLMM pools discovered directly from PancakeSwap V3 & Uniswap V3 factories
/// at block 139,789,804 (all tokens 18 decimals on BSC).
pub fn bsc_default_pools() -> Vec<PoolConfig> {
    vec![
        // WBNB/USDT (token0 = USDT 0x55d3..., token1 = WBNB 0xbb4C..., base_is_token0 = false)
        PoolConfig {
            id: "bsc:pancake_v3:wbnb-usdt:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("172fcd41e0913e95784454622d1c3724f546f849"),
            pair: "WBNB/USDT".to_string(),
            binance_symbol: "BNBUSDT".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:pancake_v3:wbnb-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("36696169c63e42cd08ce11f5deebbcebae652050"),
            pair: "WBNB/USDT".to_string(),
            binance_symbol: "BNBUSDT".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 500,
            tick_spacing: 10,
        },
        PoolConfig {
            id: "bsc:uniswap_v3:wbnb-usdt:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::UniswapV3,
            address: address!("47a90a2d92a8367a91efa1906bfc8c1e05bf10c4"),
            pair: "WBNB/USDT".to_string(),
            binance_symbol: "BNBUSDT".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:uniswap_v3:wbnb-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::UniswapV3,
            address: address!("6fe9e9de56356f7edbfcbb29fab7cd69471a4869"),
            pair: "WBNB/USDT".to_string(),
            binance_symbol: "BNBUSDT".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 500,
            tick_spacing: 10,
        },
        // WBNB/USDC (token0 = USDC 0x8AC7..., token1 = WBNB 0xbb4C..., base_is_token0 = false)
        PoolConfig {
            id: "bsc:pancake_v3:wbnb-usdc:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("f2688fb5b81049dfb7703ada5e770543770612c4"),
            pair: "WBNB/USDC".to_string(),
            binance_symbol: "BNBUSDC".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDC".to_string(),
            token0: BSC_USDC,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:pancake_v3:wbnb-usdc:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("81a9b5f18179ce2bf8f001b8a634db80771f1824"),
            pair: "WBNB/USDC".to_string(),
            binance_symbol: "BNBUSDC".to_string(),
            base_symbol: "WBNB".to_string(),
            quote_symbol: "USDC".to_string(),
            token0: BSC_USDC,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 500,
            tick_spacing: 10,
        },
        // ETH/USDT (token0 = ETH 0x2170..., token1 = USDT 0x55d3..., base_is_token0 = true)
        PoolConfig {
            id: "bsc:pancake_v3:eth-usdt:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("9f599f3d64a9d99ea21e68127bb6ce99f893da61"),
            pair: "ETH/USDT".to_string(),
            binance_symbol: "ETHUSDT".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_ETH,
            token1: BSC_USDT,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:pancake_v3:eth-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("be141893e4c6ad9272e8c04bab7e6a10604501a5"),
            pair: "ETH/USDT".to_string(),
            binance_symbol: "ETHUSDT".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_ETH,
            token1: BSC_USDT,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 500,
            tick_spacing: 10,
        },
        PoolConfig {
            id: "bsc:uniswap_v3:eth-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::UniswapV3,
            address: address!("f9878a5dd55edc120fde01893ea713a4f032229c"),
            pair: "ETH/USDT".to_string(),
            binance_symbol: "ETHUSDT".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_ETH,
            token1: BSC_USDT,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 500,
            tick_spacing: 10,
        },
        // BTCB/USDT (token0 = USDT 0x55d3..., token1 = BTCB 0x7130..., base_is_token0 = false)
        PoolConfig {
            id: "bsc:pancake_v3:btcb-usdt:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("247f51881d1e3ae0f759afb801413a6c948ef442"),
            pair: "BTCB/USDT".to_string(),
            binance_symbol: "BTCUSDT".to_string(),
            base_symbol: "BTCB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_BTCB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:pancake_v3:btcb-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("46cf1cf8c69595804ba91dfdd8d6b960c9b0a7c4"),
            pair: "BTCB/USDT".to_string(),
            binance_symbol: "BTCUSDT".to_string(),
            base_symbol: "BTCB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_BTCB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 500,
            tick_spacing: 10,
        },
        PoolConfig {
            id: "bsc:uniswap_v3:btcb-usdt:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::UniswapV3,
            address: address!("813c0decbb1097fff46d0ed6a39fb5f6a83043f4"),
            pair: "BTCB/USDT".to_string(),
            binance_symbol: "BTCUSDT".to_string(),
            base_symbol: "BTCB".to_string(),
            quote_symbol: "USDT".to_string(),
            token0: BSC_USDT,
            token1: BSC_BTCB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: false,
            fee_pips: 500,
            tick_spacing: 10,
        },
        // ETH/WBNB (token0 = ETH 0x2170..., token1 = WBNB 0xbb4C..., base_is_token0 = true)
        PoolConfig {
            id: "bsc:pancake_v3:eth-wbnb:100".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("62fcb3c1794fb95bd8b1a97f6ad5d8a7e4943a1e"),
            pair: "ETH/WBNB".to_string(),
            binance_symbol: "ETHBNB".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "WBNB".to_string(),
            token0: BSC_ETH,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 100,
            tick_spacing: 1,
        },
        PoolConfig {
            id: "bsc:pancake_v3:eth-wbnb:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::PancakeSwapV3,
            address: address!("d0e226f674bbf064f54ab47f42473ff80db98cba"),
            pair: "ETH/WBNB".to_string(),
            binance_symbol: "ETHBNB".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "WBNB".to_string(),
            token0: BSC_ETH,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 500,
            tick_spacing: 10,
        },
        PoolConfig {
            id: "bsc:uniswap_v3:eth-wbnb:500".to_string(),
            chain_id: CHAIN_ID_BSC,
            dex: DexKind::UniswapV3,
            address: address!("0f338ec12d3f7c3d77a4b9fcc1f95f3fb6ad0ea6"),
            pair: "ETH/WBNB".to_string(),
            binance_symbol: "ETHBNB".to_string(),
            base_symbol: "ETH".to_string(),
            quote_symbol: "WBNB".to_string(),
            token0: BSC_ETH,
            token1: BSC_WBNB,
            token0_decimals: 18,
            token1_decimals: 18,
            base_is_token0: true,
            fee_pips: 500,
            tick_spacing: 10,
        },
    ]
}
