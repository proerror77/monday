//! Pre-trade risk management primitives
//! - Limits, rate control, staleness, slippage guards
//! - Gross exposure projection and composable strategy/portfolio/tokenized decorators
//! - Runs in the same single-writer thread as the engine
//! - Sentinel: automated risk guard (replaces Python control_ws)

#![forbid(unsafe_code)]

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
