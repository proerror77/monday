//! Pre-trade risk management primitives
//! - Limits, rate control, staleness, slippage guards
//! - Gross exposure projection and composable strategy/portfolio/tokenized decorators
//! - Runs in the same single-writer thread as the engine
//! - Sentinel: automated risk guard (replaces Python control_ws)

#![forbid(unsafe_code)]

pub(crate) mod fast_hash {
    use std::collections::{HashMap, HashSet};
    use std::hash::{BuildHasherDefault, Hasher};

    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    #[derive(Clone, Copy)]
    pub(crate) struct FnvHasher(u64);

    impl Default for FnvHasher {
        #[inline]
        fn default() -> Self {
            Self(FNV_OFFSET_BASIS)
        }
    }

    impl Hasher for FnvHasher {
        #[inline]
        fn finish(&self) -> u64 {
            self.0
        }

        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            let mut h = self.0;
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(FNV_PRIME);
            }
            self.0 = h;
        }
    }

    pub(crate) type FnvBuildHasher = BuildHasherDefault<FnvHasher>;
    pub(crate) type FnvHashMap<K, V> = HashMap<K, V, FnvBuildHasher>;
    pub(crate) type FnvHashSet<T> = HashSet<T, FnvBuildHasher>;
}

pub mod decorators;
pub mod default_risk_manager;
pub mod exposure_projection;
pub mod reject_policy;
pub mod sentinel;

pub use decorators::{
    AccountRiskReviewer, PortfolioBudgetIndex, PortfolioBudgetRiskManager, PortfolioBudgetSpec,
    ProjectedExposureRiskManager, StrategyAwareRiskManager, StrategyOverrideLimits,
    TokenizedSecuritiesPolicy, TokenizedSecuritiesRiskManager, BINANCE_BSTOCKS_EVIDENCE_SOURCE,
};
pub use default_risk_manager::{
    CircuitBreakerPolicy, CircuitBreakerState, DefaultRiskManager, PreTradeRiskConfig,
    PrecisionNormalizer, RiskClock, RiskReport, StalenessPolicy, SystemClock, TradingWindow,
};
pub use exposure_projection::{ExposureProjection, ExposureProjector};
pub use reject_policy::{
    classify_submit_reject, SubmitRejectClass, SubmitRejectPolicy, SubmitRejectPolicyConfig,
    DEFAULT_EXPECTED_REJECT_COOLDOWN_US, DEFAULT_EXPECTED_REJECT_THRESHOLD,
    DEFAULT_FATAL_REJECT_THRESHOLD,
};
pub use sentinel::{
    Sentinel, SentinelAction, SentinelConfig, SentinelState, SentinelStats, SystemStats,
};

// Re-export canonical trait from ports
pub use ports::RiskManager;
