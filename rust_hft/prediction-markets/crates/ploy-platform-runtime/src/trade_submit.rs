use crate::execution_client::{execution_io_error, MONDAY_EXECUTION_DISABLED};
use crate::order_state_wire;
use ploy_operator_contracts::{DeploymentRuntimeMode, PaperIntentResponse};
use ploy_platform::DeploymentRecord;
use portfolio_core::prediction::{TradingIntent, TradingRuntime};
use ports::ExecutionClient;
use std::io;

fn response_for_order(
    deployment_id: String,
    order: &portfolio_core::prediction::OrderRecord,
) -> PaperIntentResponse {
    PaperIntentResponse {
        deployment_id,
        intent_id: order.intent_id.clone(),
        order_id: order.order_id.clone(),
        state: order_state_wire(order.state),
        venue_order_id: order.venue_order_id.clone(),
        rejection_reason: order.rejection_reason.clone(),
        last_error: order.last_error.clone(),
    }
}

pub fn submit_paper_intent(
    runtime: &mut TradingRuntime,
    deployment: &DeploymentRecord,
    intent: TradingIntent,
    idempotency_key: Option<&str>,
) -> io::Result<PaperIntentResponse> {
    if deployment.runtime_mode != DeploymentRuntimeMode::Paper {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only paper deployments are supported by the local trading runtime",
        ));
    }

    let deployment_id = intent.deployment_id.clone();
    if let Some(order) = runtime
        .idempotent_order(&intent, idempotency_key)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?
    {
        return Ok(response_for_order(deployment_id, order));
    }
    let order_id = format!("order-{}", intent.intent_id);
    let venue_order_id = format!("paper-{}", intent.intent_id);
    let order = runtime
        .submit_intent(intent, order_id, idempotency_key)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let order_id = order.order_id.clone();
    runtime.acknowledge_order(&order_id, venue_order_id);
    let order = runtime.order(&order_id).expect("submitted order");
    Ok(response_for_order(deployment_id, order))
}

pub async fn submit_live_intent(
    _runtime: &mut TradingRuntime,
    _client: &mut dyn ExecutionClient,
    _intent: TradingIntent,
    _idempotency_key: Option<&str>,
) -> io::Result<PaperIntentResponse> {
    Err(execution_io_error(hft_core::HftError::Config(
        MONDAY_EXECUTION_DISABLED.to_string(),
    )))
}

#[cfg(test)]
mod tests {
    use super::{submit_live_intent, submit_paper_intent};
    use crate::execution_client::MONDAY_EXECUTION_DISABLED;
    use async_trait::async_trait;
    use ploy_operator_contracts::{DeploymentState, DesiredState, ObservedState};
    use ploy_platform::DeploymentRecord;
    use portfolio_core::prediction::{IntentPurpose, TradeSide, TradingIntent, TradingRuntime};
    use rust_decimal_macros::dec;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct CountingGateway {
        submits: AtomicUsize,
    }

    #[async_trait]
    impl ports::ExecutionClient for CountingGateway {
        async fn place_order(
            &mut self,
            _intent: ports::OrderIntent,
        ) -> Result<hft_core::OrderId, hft_core::HftError> {
            self.submits.fetch_add(1, Ordering::SeqCst);
            Ok(hft_core::OrderId("venue-1".to_string()))
        }
        async fn cancel_order(
            &mut self,
            _order_id: &hft_core::OrderId,
        ) -> Result<(), hft_core::HftError> {
            Ok(())
        }
        async fn modify_order(
            &mut self,
            order_id: &hft_core::OrderId,
            _new_quantity: Option<hft_core::Quantity>,
            _new_price: Option<hft_core::Price>,
        ) -> Result<hft_core::OrderId, hft_core::HftError> {
            Ok(order_id.clone())
        }
        async fn execution_stream(
            &self,
        ) -> Result<ports::BoxStream<ports::ExecutionEvent>, hft_core::HftError> {
            Err(hft_core::HftError::Config(
                "test execution stream unavailable".into(),
            ))
        }
        async fn list_open_orders(&self) -> Result<Vec<ports::OpenOrder>, hft_core::HftError> {
            Ok(Vec::new())
        }
        async fn list_recent_fills(&self) -> Result<Vec<ports::AccountFill>, hft_core::HftError> {
            Ok(Vec::new())
        }
        async fn get_balance(&self) -> Result<Vec<ports::AccountBalance>, hft_core::HftError> {
            Ok(Vec::new())
        }
        async fn get_positions(&self) -> Result<Vec<ports::Position>, hft_core::HftError> {
            Ok(Vec::new())
        }
        async fn connect(&mut self) -> Result<(), hft_core::HftError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), hft_core::HftError> {
            Ok(())
        }
        async fn health(&self) -> ports::ConnectionHealth {
            ports::ConnectionHealth {
                connected: true,
                latency_ms: Some(0.0),
                last_heartbeat: 0,
            }
        }
    }

    fn paper_deployment() -> DeploymentRecord {
        DeploymentRecord {
            deployment_id: "example.paper".to_string(),
            bundle_id: "example".to_string(),
            runtime_mode: ploy_operator_contracts::DeploymentRuntimeMode::Paper,
            account_id: "acct-paper".to_string(),
            max_gross_exposure: Some(dec!(5)),
            deployment_state: DeploymentState::Enabled,
            desired_state: DesiredState::Running,
            observed_state: ObservedState::Running,
        }
    }

    fn intent() -> TradingIntent {
        TradingIntent {
            intent_id: "intent-1".to_string(),
            deployment_id: "example.paper".to_string(),
            market_id: "market-1".to_string(),
            token_id: "token-1".to_string(),
            side: TradeSide::Buy,
            quantity: dec!(2),
            limit_price: Some(dec!(0.45)),
            purpose: IntentPurpose::Entry,
            created_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn paper_submit_acknowledges() {
        let mut runtime = TradingRuntime::default();
        let response =
            submit_paper_intent(&mut runtime, &paper_deployment(), intent(), None).expect("submit");
        assert_eq!(response.state, "acknowledged");
        assert!(runtime.order(&response.order_id).is_some());
    }

    #[tokio::test]
    async fn paper_submit_returns_existing_result_for_idempotency_key() {
        let mut runtime = TradingRuntime::default();
        let first = submit_paper_intent(
            &mut runtime,
            &paper_deployment(),
            intent(),
            Some("request-1"),
        )
        .expect("first submit");
        let mut retry = intent();
        retry.intent_id = "intent-2".to_string();
        let second =
            submit_paper_intent(&mut runtime, &paper_deployment(), retry, Some("request-1"))
                .expect("idempotent retry");

        assert_eq!(second, first);
        assert_eq!(runtime.orders().orders().count(), 1);
    }

    #[tokio::test]
    async fn live_submit_is_fail_closed_even_with_a_swapped_client() {
        let mut runtime = TradingRuntime::default();
        let mut gateway = CountingGateway::default();
        let error = submit_live_intent(&mut runtime, &mut gateway, intent(), Some("request-1"))
            .await
            .expect_err("live submit is disabled");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains(MONDAY_EXECUTION_DISABLED));
        assert_eq!(gateway.submits.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.orders().orders().count(), 0);
    }

    #[tokio::test]
    async fn idempotency_key_rejects_mismatched_payload() {
        let mut runtime = TradingRuntime::default();
        submit_paper_intent(
            &mut runtime,
            &paper_deployment(),
            intent(),
            Some("request-1"),
        )
        .expect("first submit");
        let mut mismatched = intent();
        mismatched.quantity = dec!(1);

        let error = submit_paper_intent(
            &mut runtime,
            &paper_deployment(),
            mismatched,
            Some("request-1"),
        )
        .expect_err("payload mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
