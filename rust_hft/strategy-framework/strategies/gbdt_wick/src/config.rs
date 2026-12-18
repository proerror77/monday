use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::features::MarketSyncRegime;
use crate::GbdtWickError;

pub const EXPECTED_SYMBOL_COUNT: usize = 36;
pub const REQUIRED_ANCHOR_SYMBOL: &str = "BTCUSDT";
pub const FEATURE_COUNT: usize = 51;

pub const FROZEN_DEPTH_BPS: f64 = 200.0;
pub const SECONDARY_DEPTH_BPS_120: f64 = 120.0;
pub const FROZEN_CATASTROPHIC_SL_BPS: f64 = 800.0;
pub const FROZEN_MAX_CONCURRENT: usize = 4;
pub const FROZEN_MAX_PER_SYMBOL: usize = 1;
pub const FROZEN_TTL_MS: i64 = 3_600_000;
pub const FROZEN_CB_COOLDOWN_MS: i64 = 3_600_000;
pub const FROZEN_GRACE_WINDOW_MS: i64 = 1_500;
pub const FROZEN_TTL_SLIPPAGE_BPS: f64 = 100.0;
pub const FROZEN_SL_SLIPPAGE_BPS: f64 = 150.0;
pub const FROZEN_IOC_RETRY_MAX: u32 = 3;
pub const FROZEN_IOC_RETRY_INTERVAL_MS: i64 = 500;
pub const FROZEN_IOC_RETRY_WIDEN_BPS: f64 = 50.0;
pub const FROZEN_IOC_SLIPPAGE_CAP_BPS: f64 = 250.0;
pub const FROZEN_TP_POST_ONLY_FALLBACK_SLIPPAGE_BPS: f64 = 50.0;
pub const FROZEN_DAILY_KILL_SWITCH_PCT: f64 = -5.0;
pub const FROZEN_EMERGENCY_MAX_DD_HALT_PCT: f64 = 15.0;
pub const FROZEN_UNDER_ALLOC_WARN_RATIO: f64 = 0.60;
pub const FROZEN_MAKER_FEE_BPS: f64 = 2.0;
pub const FROZEN_TAKER_FEE_BPS: f64 = 5.5;
pub const BINANCE_USDM_TAKER_FEE_BPS: f64 = 5.0;

pub const ESTABLISHED_ALL_36: [&str; EXPECTED_SYMBOL_COUNT] = [
    "BTCUSDT",
    "ETHUSDT",
    "SOLUSDT",
    "BNBUSDT",
    "XRPUSDT",
    "DOGEUSDT",
    "ADAUSDT",
    "AVAXUSDT",
    "SUIUSDT",
    "LINKUSDT",
    "LTCUSDT",
    "BCHUSDT",
    "NEARUSDT",
    "UNIUSDT",
    "AAVEUSDT",
    "TAOUSDT",
    "HYPEUSDT",
    "ENAUSDT",
    "WLDUSDT",
    "XMRUSDT",
    "ZECUSDT",
    "1000PEPEUSDT",
    "ARBUSDT",
    "INJUSDT",
    "TRUMPUSDT",
    "FARTCOINUSDT",
    "PENGUUSDT",
    "MEMEUSDT",
    "STRKUSDT",
    "ONDOUSDT",
    "TIAUSDT",
    "ETHFIUSDT",
    "OPUSDT",
    "APTUSDT",
    "JUPUSDT",
    "WIFUSDT",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolPrecision {
    pub symbol: String,
    pub tick_size: f64,
    pub qty_step: f64,
    pub min_order_qty: f64,
    pub min_notional_value: f64,
}

impl SymbolPrecision {
    pub fn validate(&self) -> Result<(), GbdtWickError> {
        if self.symbol.trim().is_empty() {
            return Err(GbdtWickError::InvalidConfig(
                "precision symbol cannot be empty".to_string(),
            ));
        }
        for (name, val) in [
            ("tick_size", self.tick_size),
            ("qty_step", self.qty_step),
            ("min_order_qty", self.min_order_qty),
            ("min_notional_value", self.min_notional_value),
        ] {
            if !val.is_finite() || val <= 0.0 {
                return Err(GbdtWickError::InvalidConfig(format!(
                    "{}.{name}={val} must be finite and > 0",
                    self.symbol
                )));
            }
        }
        Ok(())
    }
}

/// Continuous regime-conditioned slot-sizing multipliers (RSI-R31 `P2`/`P4`).
/// Multipliers are strictly bounded in `(0.0, 1.0]` and monotonic (`isolated <= partial_sync <= broad_sync`)
/// so risk budgets never expand beyond base slot size and falsified hard-drop `0.0` policies fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegimeSizingPolicy {
    pub isolated_mult: f64,
    pub partial_sync_mult: f64,
    pub broad_sync_mult: f64,
}

impl RegimeSizingPolicy {
    /// Sealed-holdout winner `P2`: continuous soft sizing (`0.25x / 0.50x / 1.00x`).
    pub const fn p2_soft() -> Self {
        Self {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        }
    }

    /// 200bp / small-equity friendly winner `P4`: (`0.50x / 0.50x / 1.00x`).
    pub const fn p4_200bp() -> Self {
        Self {
            isolated_mult: 0.50,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        }
    }

    pub const fn uniform() -> Self {
        Self {
            isolated_mult: 1.00,
            partial_sync_mult: 1.00,
            broad_sync_mult: 1.00,
        }
    }

    #[inline]
    pub const fn multiplier_for(self, regime: MarketSyncRegime) -> f64 {
        match regime {
            MarketSyncRegime::Isolated => self.isolated_mult,
            MarketSyncRegime::PartialSync => self.partial_sync_mult,
            MarketSyncRegime::BroadSync => self.broad_sync_mult,
        }
    }

    pub fn validate(&self) -> Result<(), GbdtWickError> {
        for (name, val) in [
            ("regime_sizing.isolated_mult", self.isolated_mult),
            ("regime_sizing.partial_sync_mult", self.partial_sync_mult),
            ("regime_sizing.broad_sync_mult", self.broad_sync_mult),
        ] {
            if !val.is_finite() || val <= 0.0 || val > 1.0 {
                return Err(GbdtWickError::InvalidConfig(format!(
                    "{name}={val} must be finite within (0.0, 1.0]"
                )));
            }
        }
        if self.isolated_mult > self.partial_sync_mult
            || self.partial_sync_mult > self.broad_sync_mult
        {
            return Err(GbdtWickError::InvalidConfig(format!(
                "regime_sizing multipliers must be monotonic (isolated={} <= partial_sync={} <= broad_sync={})",
                self.isolated_mult, self.partial_sync_mult, self.broad_sync_mult
            )));
        }
        Ok(())
    }
}

/// Optional in-support dual-depth routing policy (RSI-R31 `P6`/`P7`/`P2` on `{120, 200}bp`).
/// Primary depth remains frozen at `200.0 bps`; secondary depth is strictly constrained to
/// `120.0 bps` (inside the frozen Strategy B v2 pooled model support) and gated monotonically
/// by `MarketSyncRegime`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DualDepthRoutingPolicy {
    pub secondary_depth_bps: f64,
    pub allow_secondary_in_isolated: bool,
    pub allow_secondary_in_partial_sync: bool,
    pub allow_secondary_in_broad_sync: bool,
}

impl DualDepthRoutingPolicy {
    /// Sealed-holdout #1 champion `P6`: arm `120bp` ONLY during `BroadSync`, keeping `200bp` across all regimes.
    pub const fn p6_broad_sync_only() -> Self {
        Self {
            secondary_depth_bps: SECONDARY_DEPTH_BPS_120,
            allow_secondary_in_isolated: false,
            allow_secondary_in_partial_sync: false,
            allow_secondary_in_broad_sync: true,
        }
    }

    /// Phase 3 candidate `P7`: arm `120bp` during `BroadSync` and `PartialSync`, `200bp`-only during `Isolated`.
    pub const fn p7_sync_and_partial() -> Self {
        Self {
            secondary_depth_bps: SECONDARY_DEPTH_BPS_120,
            allow_secondary_in_isolated: false,
            allow_secondary_in_partial_sync: true,
            allow_secondary_in_broad_sync: true,
        }
    }

    /// Combined `{120, 200}bp` across all regimes (`P2` when paired with `RegimeSizingPolicy::p2_soft()`).
    pub const fn p2_all_regimes() -> Self {
        Self {
            secondary_depth_bps: SECONDARY_DEPTH_BPS_120,
            allow_secondary_in_isolated: true,
            allow_secondary_in_partial_sync: true,
            allow_secondary_in_broad_sync: true,
        }
    }

    #[inline]
    pub const fn allows_secondary(self, regime: MarketSyncRegime) -> bool {
        match regime {
            MarketSyncRegime::Isolated => self.allow_secondary_in_isolated,
            MarketSyncRegime::PartialSync => self.allow_secondary_in_partial_sync,
            MarketSyncRegime::BroadSync => self.allow_secondary_in_broad_sync,
        }
    }

    pub fn validate(&self) -> Result<(), GbdtWickError> {
        check_exact_f64(
            "dual_depth_routing.secondary_depth_bps",
            self.secondary_depth_bps,
            SECONDARY_DEPTH_BPS_120,
        )?;
        if !self.allow_secondary_in_broad_sync {
            return Err(GbdtWickError::InvalidConfig(
                "dual_depth_routing.allow_secondary_in_broad_sync must be true".to_string(),
            ));
        }
        if self.allow_secondary_in_isolated && !self.allow_secondary_in_partial_sync {
            return Err(GbdtWickError::InvalidConfig(
                "dual_depth_routing cannot allow 120bp in Isolated while blocking PartialSync"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GbdtWickConfig {
    pub symbols: Vec<String>,
    pub precisions: Vec<SymbolPrecision>,
    pub initial_equity_usd: f64,
    pub depth_bps: f64,
    pub catastrophic_sl_bps: f64,
    pub max_concurrent: usize,
    pub max_per_symbol: usize,
    pub ttl_ms: i64,
    pub cb_cooldown_ms: i64,
    pub grace_window_ms: i64,
    pub ttl_slippage_bps: f64,
    pub sl_slippage_bps: f64,
    pub ioc_retry_max: u32,
    pub ioc_retry_interval_ms: i64,
    pub ioc_retry_widen_bps: f64,
    pub ioc_slippage_cap_bps: f64,
    pub tp_post_only_fallback_slippage_bps: f64,
    pub daily_kill_switch_pct: f64,
    pub emergency_max_dd_halt_pct: f64,
    pub under_alloc_warn_ratio: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime_sizing: Option<RegimeSizingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dual_depth_routing: Option<DualDepthRoutingPolicy>,
}

impl GbdtWickConfig {
    pub fn strategy_b_v2_default(
        precisions: Vec<SymbolPrecision>,
        initial_equity_usd: f64,
    ) -> Self {
        Self {
            symbols: ESTABLISHED_ALL_36
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            precisions,
            initial_equity_usd,
            depth_bps: FROZEN_DEPTH_BPS,
            catastrophic_sl_bps: FROZEN_CATASTROPHIC_SL_BPS,
            max_concurrent: FROZEN_MAX_CONCURRENT,
            max_per_symbol: FROZEN_MAX_PER_SYMBOL,
            ttl_ms: FROZEN_TTL_MS,
            cb_cooldown_ms: FROZEN_CB_COOLDOWN_MS,
            grace_window_ms: FROZEN_GRACE_WINDOW_MS,
            ttl_slippage_bps: FROZEN_TTL_SLIPPAGE_BPS,
            sl_slippage_bps: FROZEN_SL_SLIPPAGE_BPS,
            ioc_retry_max: FROZEN_IOC_RETRY_MAX,
            ioc_retry_interval_ms: FROZEN_IOC_RETRY_INTERVAL_MS,
            ioc_retry_widen_bps: FROZEN_IOC_RETRY_WIDEN_BPS,
            ioc_slippage_cap_bps: FROZEN_IOC_SLIPPAGE_CAP_BPS,
            tp_post_only_fallback_slippage_bps: FROZEN_TP_POST_ONLY_FALLBACK_SLIPPAGE_BPS,
            daily_kill_switch_pct: FROZEN_DAILY_KILL_SWITCH_PCT,
            emergency_max_dd_halt_pct: FROZEN_EMERGENCY_MAX_DD_HALT_PCT,
            under_alloc_warn_ratio: FROZEN_UNDER_ALLOC_WARN_RATIO,
            maker_fee_bps: FROZEN_MAKER_FEE_BPS,
            taker_fee_bps: FROZEN_TAKER_FEE_BPS,
            regime_sizing: None,
            dual_depth_routing: None,
        }
    }

    /// Binance USDT-M VIP0 variant of Strategy B v2 (`maker = 2.0 bps`, `taker = 5.0 bps`).
    pub fn strategy_b_v2_binance_usdm(
        precisions: Vec<SymbolPrecision>,
        initial_equity_usd: f64,
    ) -> Self {
        let mut cfg = Self::strategy_b_v2_default(precisions, initial_equity_usd);
        cfg.taker_fee_bps = BINANCE_USDM_TAKER_FEE_BPS;
        cfg
    }

    pub fn validate(&self) -> Result<(), GbdtWickError> {
        if self.symbols.len() != EXPECTED_SYMBOL_COUNT {
            return Err(GbdtWickError::InvalidConfig(format!(
                "symbols length must be {EXPECTED_SYMBOL_COUNT}, got {}",
                self.symbols.len()
            )));
        }
        let mut sym_set = HashSet::with_capacity(self.symbols.len());
        for sym in &self.symbols {
            if sym.trim().is_empty() {
                return Err(GbdtWickError::InvalidConfig(
                    "symbol cannot be empty".to_string(),
                ));
            }
            if !sym_set.insert(sym.as_str()) {
                return Err(GbdtWickError::InvalidConfig(format!(
                    "duplicate symbol '{sym}'"
                )));
            }
        }
        if !sym_set.contains(REQUIRED_ANCHOR_SYMBOL) {
            return Err(GbdtWickError::InvalidConfig(format!(
                "required anchor symbol '{REQUIRED_ANCHOR_SYMBOL}' missing"
            )));
        }

        if self.precisions.len() != self.symbols.len() {
            return Err(GbdtWickError::InvalidConfig(format!(
                "precisions length {} must match symbols length {}",
                self.precisions.len(),
                self.symbols.len()
            )));
        }
        let mut prec_set = HashSet::with_capacity(self.precisions.len());
        for prec in &self.precisions {
            prec.validate()?;
            if !sym_set.contains(prec.symbol.as_str()) {
                return Err(GbdtWickError::InvalidConfig(format!(
                    "precision symbol '{}' is not in symbols universe",
                    prec.symbol
                )));
            }
            if !prec_set.insert(prec.symbol.as_str()) {
                return Err(GbdtWickError::InvalidConfig(format!(
                    "duplicate precision entry for '{}'",
                    prec.symbol
                )));
            }
        }

        if !self.initial_equity_usd.is_finite() || self.initial_equity_usd <= 0.0 {
            return Err(GbdtWickError::InvalidConfig(format!(
                "initial_equity_usd={} must be finite and > 0",
                self.initial_equity_usd
            )));
        }

        check_exact_f64("depth_bps", self.depth_bps, FROZEN_DEPTH_BPS)?;
        check_exact_f64(
            "catastrophic_sl_bps",
            self.catastrophic_sl_bps,
            FROZEN_CATASTROPHIC_SL_BPS,
        )?;
        check_exact_usize("max_concurrent", self.max_concurrent, FROZEN_MAX_CONCURRENT)?;
        check_exact_usize("max_per_symbol", self.max_per_symbol, FROZEN_MAX_PER_SYMBOL)?;
        check_exact_i64("ttl_ms", self.ttl_ms, FROZEN_TTL_MS)?;
        check_exact_i64("cb_cooldown_ms", self.cb_cooldown_ms, FROZEN_CB_COOLDOWN_MS)?;
        check_exact_i64(
            "grace_window_ms",
            self.grace_window_ms,
            FROZEN_GRACE_WINDOW_MS,
        )?;
        check_exact_f64(
            "ttl_slippage_bps",
            self.ttl_slippage_bps,
            FROZEN_TTL_SLIPPAGE_BPS,
        )?;
        check_exact_f64(
            "sl_slippage_bps",
            self.sl_slippage_bps,
            FROZEN_SL_SLIPPAGE_BPS,
        )?;
        if self.ioc_retry_max != FROZEN_IOC_RETRY_MAX {
            return Err(GbdtWickError::InvalidConfig(format!(
                "ioc_retry_max must be {FROZEN_IOC_RETRY_MAX}, got {}",
                self.ioc_retry_max
            )));
        }
        check_exact_i64(
            "ioc_retry_interval_ms",
            self.ioc_retry_interval_ms,
            FROZEN_IOC_RETRY_INTERVAL_MS,
        )?;
        check_exact_f64(
            "ioc_retry_widen_bps",
            self.ioc_retry_widen_bps,
            FROZEN_IOC_RETRY_WIDEN_BPS,
        )?;
        check_exact_f64(
            "ioc_slippage_cap_bps",
            self.ioc_slippage_cap_bps,
            FROZEN_IOC_SLIPPAGE_CAP_BPS,
        )?;
        check_exact_f64(
            "tp_post_only_fallback_slippage_bps",
            self.tp_post_only_fallback_slippage_bps,
            FROZEN_TP_POST_ONLY_FALLBACK_SLIPPAGE_BPS,
        )?;
        check_exact_f64(
            "daily_kill_switch_pct",
            self.daily_kill_switch_pct,
            FROZEN_DAILY_KILL_SWITCH_PCT,
        )?;
        check_exact_f64(
            "emergency_max_dd_halt_pct",
            self.emergency_max_dd_halt_pct,
            FROZEN_EMERGENCY_MAX_DD_HALT_PCT,
        )?;
        check_exact_f64(
            "under_alloc_warn_ratio",
            self.under_alloc_warn_ratio,
            FROZEN_UNDER_ALLOC_WARN_RATIO,
        )?;
        check_exact_f64("maker_fee_bps", self.maker_fee_bps, FROZEN_MAKER_FEE_BPS)?;
        let valid_taker_fee = self.taker_fee_bps.is_finite()
            && ((self.taker_fee_bps - FROZEN_TAKER_FEE_BPS).abs() <= 1e-12
                || (self.taker_fee_bps - BINANCE_USDM_TAKER_FEE_BPS).abs() <= 1e-12);
        if !valid_taker_fee {
            return Err(GbdtWickError::InvalidConfig(format!(
                "taker_fee_bps must equal {FROZEN_TAKER_FEE_BPS} or {BINANCE_USDM_TAKER_FEE_BPS}, got {}",
                self.taker_fee_bps
            )));
        }

        if let Some(policy) = self.regime_sizing {
            policy.validate()?;
        }
        if let Some(routing) = self.dual_depth_routing {
            routing.validate()?;
        }

        Ok(())
    }

    pub fn precision_by_symbol_index(&self) -> Result<Vec<SymbolPrecision>, GbdtWickError> {
        let map: HashMap<&str, &SymbolPrecision> = self
            .precisions
            .iter()
            .map(|p| (p.symbol.as_str(), p))
            .collect();
        let mut ordered = Vec::with_capacity(self.symbols.len());
        for sym in &self.symbols {
            let prec = map.get(sym.as_str()).ok_or_else(|| {
                GbdtWickError::InvalidConfig(format!("missing precision for symbol '{sym}'"))
            })?;
            ordered.push((*prec).clone());
        }
        Ok(ordered)
    }
}

fn check_exact_f64(name: &str, actual: f64, expected: f64) -> Result<(), GbdtWickError> {
    if !actual.is_finite() || (actual - expected).abs() > 1e-12 {
        return Err(GbdtWickError::InvalidConfig(format!(
            "{name} must equal {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn check_exact_usize(name: &str, actual: usize, expected: usize) -> Result<(), GbdtWickError> {
    if actual != expected {
        return Err(GbdtWickError::InvalidConfig(format!(
            "{name} must equal {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn check_exact_i64(name: &str, actual: i64, expected: i64) -> Result<(), GbdtWickError> {
    if actual != expected {
        return Err(GbdtWickError::InvalidConfig(format!(
            "{name} must equal {expected}, got {actual}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_precisions() -> Vec<SymbolPrecision> {
        ESTABLISHED_ALL_36
            .iter()
            .map(|sym| SymbolPrecision {
                symbol: (*sym).to_string(),
                tick_size: 0.01,
                qty_step: 0.001,
                min_order_qty: 0.001,
                min_notional_value: 5.0,
            })
            .collect()
    }

    #[test]
    fn default_config_validates() {
        let cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_non_frozen_depth_and_missing_btc() {
        let mut cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        cfg.depth_bps = 120.0;
        assert!(cfg.validate().is_err());

        let mut cfg2 = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
        cfg2.symbols[0] = "NOTBTCUSDT".to_string();
        cfg2.precisions[0].symbol = "NOTBTCUSDT".to_string();
        assert!(cfg2.validate().is_err());
    }

    #[test]
    fn binance_usdm_config_uses_5_0_taker_fee_and_rejects_arbitrary_fees() {
        let cfg = GbdtWickConfig::strategy_b_v2_binance_usdm(test_precisions(), 1000.0);
        assert!((cfg.maker_fee_bps - 2.0).abs() <= 1e-12);
        assert!((cfg.taker_fee_bps - 5.0).abs() <= 1e-12);
        assert!(cfg.validate().is_ok());

        let mut bad = cfg;
        bad.taker_fee_bps = 4.0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn regime_sizing_policy_validates_presets_and_rejects_invalid_or_inverted_multipliers() {
        for preset in [
            RegimeSizingPolicy::p2_soft(),
            RegimeSizingPolicy::p4_200bp(),
            RegimeSizingPolicy::uniform(),
        ] {
            let mut cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
            cfg.regime_sizing = Some(preset);
            assert!(cfg.validate().is_ok());
        }

        for bad_policy in [
            RegimeSizingPolicy {
                isolated_mult: 0.0,
                partial_sync_mult: 0.5,
                broad_sync_mult: 1.0,
            },
            RegimeSizingPolicy {
                isolated_mult: -0.25,
                partial_sync_mult: 0.5,
                broad_sync_mult: 1.0,
            },
            RegimeSizingPolicy {
                isolated_mult: 0.25,
                partial_sync_mult: 0.5,
                broad_sync_mult: 1.25,
            },
            RegimeSizingPolicy {
                isolated_mult: 0.75,
                partial_sync_mult: 0.5,
                broad_sync_mult: 1.0,
            },
            RegimeSizingPolicy {
                isolated_mult: f64::NAN,
                partial_sync_mult: 0.5,
                broad_sync_mult: 1.0,
            },
        ] {
            let mut cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
            cfg.regime_sizing = Some(bad_policy);
            assert!(
                cfg.validate().is_err(),
                "must reject invalid regime_sizing {bad_policy:?}"
            );
        }
    }

    #[test]
    fn dual_depth_routing_validates_in_support_presets_and_rejects_out_of_support_or_inverted() {
        for preset in [
            DualDepthRoutingPolicy::p6_broad_sync_only(),
            DualDepthRoutingPolicy::p7_sync_and_partial(),
            DualDepthRoutingPolicy::p2_all_regimes(),
        ] {
            let mut cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
            cfg.dual_depth_routing = Some(preset);
            assert!(cfg.validate().is_ok());
        }

        for bad in [
            DualDepthRoutingPolicy {
                secondary_depth_bps: 80.0,
                allow_secondary_in_isolated: false,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: true,
            },
            DualDepthRoutingPolicy {
                secondary_depth_bps: 120.0,
                allow_secondary_in_isolated: false,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: false,
            },
            DualDepthRoutingPolicy {
                secondary_depth_bps: 120.0,
                allow_secondary_in_isolated: true,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: true,
            },
        ] {
            let mut cfg = GbdtWickConfig::strategy_b_v2_default(test_precisions(), 1000.0);
            cfg.dual_depth_routing = Some(bad);
            assert!(cfg.validate().is_err(), "must reject {bad:?}");
        }
    }
}
