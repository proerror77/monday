//! Common types shared across execution adapters.

use crate::ExecutionAlert;
use std::sync::Arc;

/// Execution mode for adapters
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode {
    /// Paper trading (simulated execution)
    #[default]
    Paper,
    /// Live trading (real execution)
    Live,
    /// Testnet trading (real API, fake money)
    Testnet,
}

/// Alert callback type for execution alerts
///
/// Used by adapters to notify external systems about circuit breaker
/// state changes and other execution-related events.
pub type AlertCallback = Arc<dyn Fn(ExecutionAlert) + Send + Sync>;
