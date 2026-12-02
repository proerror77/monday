//! Pre-trade risk management primitives
//! - Limits, rate control, staleness, slippage guards
//! - Gross exposure projection and composable strategy/portfolio/tokenized decorators
//! - Runs in the same single-writer thread as the engine
//! - Sentinel: automated risk guard (replaces Python control_ws)

pub mod decorators;
pub mod default_risk_manager;
pub mod enhanced_risk_manager;
pub mod exposure_projection;
pub mod sentinel;

pub use decorators::{
    AccountRiskReviewer, PortfolioBudgetIndex, PortfolioBudgetRiskManager, PortfolioBudgetSpec,
    ProjectedExposureRiskManager, StrategyAwareRiskManager, StrategyOverrideLimits,
    TokenizedSecuritiesPolicy, TokenizedSecuritiesRiskManager, BINANCE_BSTOCKS_EVIDENCE_SOURCE,
};
pub use default_risk_manager::{DefaultRiskManager, PrecisionNormalizer, RiskConfig};
pub use enhanced_risk_manager::{
    EnhancedRiskConfig, EnhancedRiskManager, RiskReport, TradingWindow,
};
pub use exposure_projection::{ExposureProjection, ExposureProjector};
pub use sentinel::{
    Sentinel, SentinelAction, SentinelConfig, SentinelState, SentinelStats, SystemStats,
};

// Re-export canonical trait from ports
pub use ports::RiskManager;
