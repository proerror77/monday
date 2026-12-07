//! Shared venue resilience, alerting, HTTP client initialization, and
//! order-envelope validation helpers for execution adapters.

use crate::adapter_common::AlertCallback;
use crate::resilience::{
    CircuitBreakerConfig, CircuitState, ExecutionAlert, ExecutionAlertType, ExecutorStats,
    ResilientExecutor, RetryConfig,
};
use hft_core::{HftError, HftResult};
use ports::OrderIntentEnvelope;
use std::future::Future;
use std::sync::Arc;
use tracing::info;

/// Shared resilience & alerting bridge embedded by CEX execution adapters.
pub struct VenueResilienceBridge {
    venue: &'static str,
    resilient_executor: Option<Arc<ResilientExecutor>>,
    alert_callback: Option<AlertCallback>,
}

impl VenueResilienceBridge {
    pub fn new(venue: &'static str) -> Self {
        Self {
            venue,
            resilient_executor: None,
            alert_callback: None,
        }
    }

    pub fn set_alert_callback<F>(&mut self, callback: F)
    where
        F: Fn(ExecutionAlert) + Send + Sync + 'static,
    {
        self.alert_callback = Some(Arc::new(callback));
    }

    pub fn has_alert_callback(&self) -> bool {
        self.alert_callback.is_some()
    }

    pub fn has_executor(&self) -> bool {
        self.resilient_executor.is_some()
    }

    pub fn set_executor(&mut self, executor: Arc<ResilientExecutor>) {
        self.resilient_executor = Some(executor);
    }

    /// Initialize `ResilientExecutor` with the standard adapter circuit-breaker
    /// and retry policy and attach any configured alert callback.
    pub fn init_default_executor(&mut self, retry_on_init_error: bool) {
        let retry_config = RetryConfig {
            max_retries: 3,
            initial_delay_ms: 100,
            max_delay_ms: 5000,
            backoff_multiplier: 2.0,
            retry_on_init_error,
        };
        let cb_config = CircuitBreakerConfig {
            failure_threshold: 5,
            open_duration_secs: 30,
            half_open_max_requests: 3,
            half_open_success_threshold: 2,
        };
        self.init_executor(retry_config, cb_config);
    }

    /// Initialize `ResilientExecutor` with explicit retry and circuit-breaker
    /// policies and wire circuit state transitions to `alert_callback`.
    pub fn init_executor(&mut self, retry_config: RetryConfig, cb_config: CircuitBreakerConfig) {
        let venue = self.venue;
        let mut executor = ResilientExecutor::new(venue, retry_config, cb_config);
        if let Some(ref alert_cb) = self.alert_callback {
            let alert_cb = Arc::clone(alert_cb);
            executor = executor.with_alert_callback(move |cb_alert| {
                let alert_type = match cb_alert.state {
                    CircuitState::Open => ExecutionAlertType::CircuitOpen,
                    CircuitState::Closed => ExecutionAlertType::CircuitRecovered,
                    CircuitState::HalfOpen => return,
                };
                let alert = ExecutionAlert::new(alert_type, venue, "execution", &cb_alert.message)
                    .with_failure_count(cb_alert.failure_count);
                alert_cb(alert);
            });
        }
        self.resilient_executor = Some(Arc::new(executor));
    }

    pub fn stats(&self) -> Option<ExecutorStats> {
        self.resilient_executor.as_ref().map(|e| e.stats())
    }

    pub async fn circuit_state(&self) -> Option<CircuitState> {
        if let Some(ref executor) = self.resilient_executor {
            Some(executor.circuit_breaker.state().await)
        } else {
            None
        }
    }

    pub async fn reset_circuit_breaker(&self) {
        if let Some(ref executor) = self.resilient_executor {
            executor.circuit_breaker.reset().await;
            info!(venue = self.venue, "熔斷器已手動重置");
        }
    }

    pub async fn execute<T, F, Fut>(&self, operation: F) -> HftResult<T>
    where
        F: FnMut() -> Fut + Clone,
        Fut: Future<Output = HftResult<T>>,
    {
        if let Some(ref executor) = self.resilient_executor {
            executor.execute(operation).await
        } else {
            let mut op = operation;
            op().await
        }
    }

    pub fn send_alert(&self, alert: ExecutionAlert) {
        if let Some(ref callback) = self.alert_callback {
            callback(alert);
        }
    }

    /// Emit an alert if the resilient executor's circuit breaker is currently open.
    pub async fn alert_if_circuit_open(
        &self,
        alert_type: ExecutionAlertType,
        operation: &str,
        message: impl Into<String>,
        error: &HftError,
    ) {
        if let Some(ref executor) = self.resilient_executor {
            if executor.circuit_breaker.state().await == CircuitState::Open {
                self.send_alert(
                    ExecutionAlert::new(alert_type, self.venue, operation, message)
                        .with_error(error.to_string()),
                );
            }
        }
    }
}

/// Lazily initialize an `integration::http::HttpClient` in `slot`.
#[cfg(feature = "ws-transport")]
pub fn ensure_http_client(
    slot: &mut Option<integration::http::HttpClient>,
    base_url: &str,
    timeout_ms: u64,
    user_agent: &str,
) -> HftResult<()> {
    if slot.is_none() {
        let cfg = integration::http::HttpClientConfig {
            base_url: base_url.to_string(),
            timeout_ms,
            user_agent: user_agent.to_string(),
        };
        *slot = Some(
            integration::http::HttpClient::new(cfg)
                .map_err(|error| HftError::Network(error.to_string()))?,
        );
    }
    Ok(())
}

/// Validate a CEX `OrderIntentEnvelope` before submission and check its
/// `client_order_id` against venue character constraints (1-36 ASCII bytes).
pub fn validate_cex_envelope_order_id(
    envelope: &OrderIntentEnvelope,
    allowed_extra: &[u8],
    invalid_id_message: &str,
) -> HftResult<String> {
    envelope
        .validate_cex_pre_execution(hft_core::now_micros(), None)
        .map_err(|reason| HftError::Execution(format!("execution envelope rejected: {reason:?}")))?;
    let client_order_id = envelope.client_order_id.clone();
    if client_order_id.is_empty()
        || client_order_id.len() > 36
        || !client_order_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || allowed_extra.contains(&byte))
    {
        return Err(HftError::InvalidOrder(invalid_id_message.to_string()));
    }
    Ok(client_order_id)
}

/// Validate a prediction-market `OrderIntentEnvelope` before submission.
pub fn validate_prediction_envelope(
    envelope: &OrderIntentEnvelope,
    error_prefix: &str,
) -> HftResult<()> {
    envelope
        .validate_pre_execution(hft_core::now_micros(), None)
        .map_err(|reason| HftError::InvalidOrder(format!("{error_prefix}: {reason:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn bridge_wires_circuit_state_and_alerts() {
        let alerts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&alerts);
        let mut bridge = VenueResilienceBridge::new("test-venue");
        bridge.set_alert_callback(move |_alert| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert!(bridge.has_alert_callback());
        assert!(!bridge.has_executor());

        bridge.init_default_executor(true);
        assert!(bridge.has_executor());
        assert_eq!(bridge.circuit_state().await, Some(CircuitState::Closed));
        assert!(bridge.stats().is_some());

        bridge.reset_circuit_breaker().await;
        assert_eq!(bridge.circuit_state().await, Some(CircuitState::Closed));

        bridge.send_alert(ExecutionAlert::new(
            ExecutionAlertType::CircuitOpen,
            "test-venue",
            "test",
            "manual alert",
        ));
        assert_eq!(alerts.load(Ordering::SeqCst), 1);
    }
}
