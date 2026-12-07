#![forbid(unsafe_code)]

//! Execution layer
//! - Unifies live (REST + private WS) and simulation under `ports::ExecutionClient`
//! - No strategy or risk logic here

pub mod adapter_common;
pub mod resilience;
pub mod venue_bridge;
#[cfg(feature = "ws-transport")]
pub mod ws_order;

pub use adapter_common::{AlertCallback, ExecutionMode};
pub use resilience::{
    is_retryable, retry_with_backoff, CircuitBreaker, CircuitBreakerConfig, CircuitState,
    ExecutionAlert, ExecutionAlertType, ExecutorStats, ResilientExecutor, RetryConfig,
};
pub use venue_bridge::{
    validate_cex_envelope_order_id, validate_prediction_envelope, VenueResilienceBridge,
};
#[cfg(feature = "ws-transport")]
pub use venue_bridge::ensure_http_client;
#[cfg(feature = "ws-transport")]
pub use ws_order::{
    NoopWsOrderHandshake, WsOrderAttempt, WsOrderHandshake, WsOrderSocket, WsOrderTransport,
    WsOrderTransportConfig,
};
