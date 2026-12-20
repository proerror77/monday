use clap::ValueEnum;
use hft_fs_safety::sha256_bytes;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::{DeepWickError, DwResult};

pub const SPEC_VERSION: &str = "monday.deep_wick_live.v1";
pub const MARKET_REF_SYMBOL: &str = "BTCUSDT";

pub const CANONICAL_UNIVERSE_36: [&str; 36] = [
    "1000PEPEUSDT",
    "AAVEUSDT",
    "ADAUSDT",
    "APTUSDT",
    "ARBUSDT",
    "ATOMUSDT",
    "AVAXUSDT",
    "BCHUSDT",
    "BNBUSDT",
    "DOGEUSDT",
    "DOTUSDT",
    "ENAUSDT",
    "FARTCOINUSDT",
    "FILUSDT",
    "HYPEUSDT",
    "INJUSDT",
    "JUPUSDT",
    "LINKUSDT",
    "LTCUSDT",
    "MEMEUSDT",
    "NEARUSDT",
    "ONDOUSDT",
    "OPUSDT",
    "PENGUUSDT",
    "SOLUSDT",
    "STRKUSDT",
    "SUIUSDT",
    "TAOUSDT",
    "TIAUSDT",
    "TRUMPUSDT",
    "UNIUSDT",
    "WIFUSDT",
    "WLDUSDT",
    "XMRUSDT",
    "XRPUSDT",
    "ZECUSDT",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[value(name = "shadow")]
    Shadow,
    #[value(name = "live_small")]
    LiveSmall,
}

impl ExecutionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::LiveSmall => "live_small",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionMode {
    type Err = DeepWickError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "shadow" => Ok(Self::Shadow),
            "live_small" => Ok(Self::LiveSmall),
            other => Err(DeepWickError::Envelope(format!(
                "unsupported execution mode: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
pub enum StrategyProfile {
    #[serde(rename = "deep_wick_180_micro")]
    #[value(name = "deep_wick_180_micro")]
    DeepWick180Micro,
    #[serde(rename = "deep_wick_200_micro")]
    #[value(name = "deep_wick_200_micro")]
    DeepWick200Micro,
    #[serde(rename = "deep_wick_180_3x")]
    #[value(name = "deep_wick_180_3x")]
    DeepWick1803x,
    #[serde(rename = "deep_wick_180_3x_lev")]
    #[value(name = "deep_wick_180_3x_lev")]
    DeepWick1803xLev,
    #[serde(rename = "deep_wick_180_5x")]
    #[value(name = "deep_wick_180_5x")]
    DeepWick1805x,
}

impl StrategyProfile {
    pub const ALL: [Self; 5] = [
        Self::DeepWick180Micro,
        Self::DeepWick200Micro,
        Self::DeepWick1803x,
        Self::DeepWick1803xLev,
        Self::DeepWick1805x,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeepWick180Micro => "deep_wick_180_micro",
            Self::DeepWick200Micro => "deep_wick_200_micro",
            Self::DeepWick1803x => "deep_wick_180_3x",
            Self::DeepWick1803xLev => "deep_wick_180_3x_lev",
            Self::DeepWick1805x => "deep_wick_180_5x",
        }
    }
}

impl fmt::Display for StrategyProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StrategyProfile {
    type Err = DeepWickError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "deep_wick_180_micro" => Ok(Self::DeepWick180Micro),
            "deep_wick_200_micro" => Ok(Self::DeepWick200Micro),
            "deep_wick_180_3x" => Ok(Self::DeepWick1803x),
            "deep_wick_180_3x_lev" => Ok(Self::DeepWick1803xLev),
            "deep_wick_180_5x" => Ok(Self::DeepWick1805x),
            other => Err(DeepWickError::Envelope(format!(
                "unsupported strategy profile: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DeepWickSpec {
    pub anchor_max_age_ms: i64,
    pub catastrophic_sl_bps: f64,
    pub cb_btc_r15m_bps: f64,
    pub cb_btc_r60m_bps: f64,
    pub cb_cooldown_seconds: i64,
    pub cb_cs_frac_down_15m: f64,
    pub cb_cs_med_r15m_bps: f64,
    pub cb_wick_count_15m: usize,
    pub cb_wick_drop_bps: f64,
    pub clip_usd: f64,
    pub daily_new_entry_halt_usd: f64,
    pub depth_bps: f64,
    pub emergency_account_dd_pct: f64,
    pub emergency_daily_loss_usd: f64,
    pub market_ref_symbol: &'static str,
    pub max_concurrent: usize,
    pub max_entry_spread_bps: f64,
    pub max_nav_usd: f64,
    pub max_order_usd_cap: f64,
    pub max_slippage_bps: f64,
    pub min_nav_usd: f64,
    pub min_ready_universe_symbols: usize,
    pub min_warmup_bars: usize,
    pub profile: &'static str,
    pub quote_ttl_seconds: i64,
    pub spec_version: &'static str,
    pub symbol_cooldown_seconds: i64,
    pub ticker_stale_ms: i64,
    pub tp_bps: f64,
    pub trigger_arm_bps: f64,
    pub ttl_seconds: i64,
    pub universe: &'static [&'static str],
    pub ws_stale_ms: i64,
}

const SPEC_DEEP_WICK_180_MICRO: DeepWickSpec = DeepWickSpec {
    anchor_max_age_ms: 180_000,
    catastrophic_sl_bps: 800.0,
    cb_btc_r15m_bps: -150.0,
    cb_btc_r60m_bps: -250.0,
    cb_cooldown_seconds: 3600,
    cb_cs_frac_down_15m: 0.90,
    cb_cs_med_r15m_bps: -80.0,
    cb_wick_count_15m: 8,
    cb_wick_drop_bps: -120.0,
    clip_usd: 45.0,
    daily_new_entry_halt_usd: 5.0,
    depth_bps: 180.0,
    emergency_account_dd_pct: 0.25,
    emergency_daily_loss_usd: 15.0,
    market_ref_symbol: MARKET_REF_SYMBOL,
    max_concurrent: 3,
    max_entry_spread_bps: 60.0,
    max_nav_usd: 2000.0,
    max_order_usd_cap: 55.0,
    max_slippage_bps: 35.0,
    min_nav_usd: 50.0,
    min_ready_universe_symbols: 24,
    min_warmup_bars: 65,
    profile: "deep_wick_180_micro",
    quote_ttl_seconds: 60,
    spec_version: SPEC_VERSION,
    symbol_cooldown_seconds: 3600,
    ticker_stale_ms: 30_000,
    tp_bps: 180.0,
    trigger_arm_bps: 105.0,
    ttl_seconds: 3600,
    universe: &CANONICAL_UNIVERSE_36,
    ws_stale_ms: 15_000,
};

const SPEC_DEEP_WICK_200_MICRO: DeepWickSpec = DeepWickSpec {
    profile: "deep_wick_200_micro",
    depth_bps: 200.0,
    trigger_arm_bps: 120.0,
    tp_bps: 200.0,
    clip_usd: 35.0,
    max_order_usd_cap: 45.0,
    ..SPEC_DEEP_WICK_180_MICRO
};

const SPEC_DEEP_WICK_180_3X: DeepWickSpec = DeepWickSpec {
    profile: "deep_wick_180_3x",
    clip_usd: 135.0,
    daily_new_entry_halt_usd: 15.0,
    emergency_daily_loss_usd: 45.0,
    max_order_usd_cap: 165.0,
    min_nav_usd: 200.0,
    ..SPEC_DEEP_WICK_180_MICRO
};

const SPEC_DEEP_WICK_180_3X_LEV: DeepWickSpec = DeepWickSpec {
    profile: "deep_wick_180_3x_lev",
    clip_usd: 135.0,
    max_concurrent: 2,
    daily_new_entry_halt_usd: 10.0,
    emergency_daily_loss_usd: 20.0,
    max_order_usd_cap: 165.0,
    min_nav_usd: 60.0,
    ..SPEC_DEEP_WICK_180_MICRO
};

const SPEC_DEEP_WICK_180_5X: DeepWickSpec = DeepWickSpec {
    profile: "deep_wick_180_5x",
    clip_usd: 225.0,
    daily_new_entry_halt_usd: 25.0,
    emergency_daily_loss_usd: 75.0,
    max_order_usd_cap: 275.0,
    min_nav_usd: 350.0,
    max_nav_usd: 3000.0,
    ..SPEC_DEEP_WICK_180_MICRO
};

pub const fn spec_for_profile(profile: StrategyProfile) -> DeepWickSpec {
    match profile {
        StrategyProfile::DeepWick180Micro => SPEC_DEEP_WICK_180_MICRO,
        StrategyProfile::DeepWick200Micro => SPEC_DEEP_WICK_200_MICRO,
        StrategyProfile::DeepWick1803x => SPEC_DEEP_WICK_180_3X,
        StrategyProfile::DeepWick1803xLev => SPEC_DEEP_WICK_180_3X_LEV,
        StrategyProfile::DeepWick1805x => SPEC_DEEP_WICK_180_5X,
    }
}

pub fn canonical_spec_bytes(profile: StrategyProfile) -> DwResult<Vec<u8>> {
    let spec = spec_for_profile(profile);
    serde_json::to_vec(&spec)
        .map_err(|err| DeepWickError::Runtime(format!("serialize canonical spec failed: {err}")))
}

pub fn spec_sha256(profile: StrategyProfile) -> DwResult<String> {
    let bytes = canonical_spec_bytes(profile)?;
    Ok(sha256_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn canonical_universe_has_36_unique_non_btc_eth_symbols() {
        assert_eq!(CANONICAL_UNIVERSE_36.len(), 36);
        let uniq: HashSet<&str> = CANONICAL_UNIVERSE_36.into_iter().collect();
        assert_eq!(uniq.len(), 36);
        assert!(!uniq.contains("BTCUSDT"));
        assert!(!uniq.contains("ETHUSDT"));
    }

    #[test]
    fn spec_sha256_matches_python_canonical_digests_byte_for_byte() {
        assert_eq!(
            spec_sha256(StrategyProfile::DeepWick180Micro).unwrap(),
            "c9d50bdaaa963269ef9c981665a0e9352d71b16d6f36cc49c37e7c0fc158b0b9"
        );
        assert_eq!(
            spec_sha256(StrategyProfile::DeepWick200Micro).unwrap(),
            "5af7dc922ef15c03f6ad7e37fb8de11806d520da8ba40169a2f847424319f90a"
        );
        assert_eq!(
            spec_sha256(StrategyProfile::DeepWick1803x).unwrap(),
            "03f30a54619ee5d6826c2e7ea2c0abdccdaa59b37108164d2430be43ced3b687"
        );
        assert_eq!(
            spec_sha256(StrategyProfile::DeepWick1803xLev).unwrap(),
            "aa13345efec0dbfa03f6fb4ded2f6f74ac6b66c0ecb38e7c306ce4aa0084fd4b"
        );
        assert_eq!(
            spec_sha256(StrategyProfile::DeepWick1805x).unwrap(),
            "42398c4334a2b911fb3ead1900fa937500d05016f3d4f5068c7b68ab9dae9cfa"
        );
    }
}
