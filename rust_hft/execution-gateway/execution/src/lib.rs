//! Execution layer
//! - Unifies live (REST + private WS) and simulation under `ports::ExecutionClient`
//! - No strategy or risk logic here

pub mod adapter_common;
pub mod resilience;

pub use adapter_common::{AlertCallback, ExecutionMode};
pub use resilience::{
    is_retryable, retry_with_backoff, CircuitBreaker, CircuitBreakerConfig, CircuitState,
    ExecutionAlert, ExecutionAlertType, ExecutorStats, ResilientExecutor, RetryConfig,
};
