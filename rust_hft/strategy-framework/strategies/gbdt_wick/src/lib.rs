#![forbid(unsafe_code)]

mod checkpoint;
pub mod config;
pub mod dual_liq_shadow;
pub mod engine;
pub mod features;
pub mod micro_toxicity;
pub mod quantize;
pub mod ring_buffer;
pub mod rolling_quantile;
pub mod state;
pub mod strategy;

pub use config::{DualDepthRoutingPolicy, RegimeSizingPolicy};
pub use dual_liq_shadow::{
    is_long_liquidation, DualLiqShadowConfig, DualLiqShadowSnapshot, DualLiqShadowTracker,
    LiquidationVenue, RawLiquidationSide, HAWKES_FAST_1S_HALFLIFE_SECS, HAWKES_LOG_MARK_SCALE_USD,
    HAWKES_TELEMETRY_LOG_LOG15_FLOOR, HAWKES_TELEMETRY_LOG_USD_FLOOR, HAWKES_USD_15S_HALFLIFE_SECS,
    HAWKES_USD_30S_HALFLIFE_SECS, SHADOW_DUAL_LIQ_MARKET_60S_THRESHOLD_USD,
    SHADOW_DUAL_LIQ_SYMBOL_60S_THRESHOLD_USD, SHADOW_DUAL_LIQ_WINDOW_SECS,
};
pub use features::{classify_market_sync_regime, MarketRegimeSnapshot, MarketSyncRegime};
pub use micro_toxicity::{
    MicroLiqInput, MicroTickerMetaInput, MicroToxicityEval, MicroToxicityGuard,
    MicroToxicityGuardConfig, MicroToxicityMode, MicroToxicityTelemetry, MicroTradeInput,
    PrimaryBboInput,
};
pub use strategy::{GbdtWickStrategy, GbdtWickStrategyConfig, MicroToxicityStrategyConfig};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum GbdtWickError {
    #[error("invalid strategy configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid ring buffer operation: {0}")]
    InvalidRingBuffer(String),
    #[error("invalid rolling quantile operation: {0}")]
    InvalidRollingQuantile(String),
    #[error("invalid persisted state: {0}")]
    InvalidState(String),
    #[error("state I/O error: {0}")]
    StateIo(String),
    #[error("model inference error: {0}")]
    ModelInference(String),
    #[error("invalid execution event: {0}")]
    InvalidExecutionEvent(String),
}
