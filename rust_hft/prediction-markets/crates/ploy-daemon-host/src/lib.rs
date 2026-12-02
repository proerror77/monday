pub mod config;
pub mod events;
pub mod http;
pub mod reports;
pub mod runtime;

#[cfg(test)]
pub(crate) mod test_support {
    use async_trait::async_trait;
    use hft_core::{HftError, OrderId};
    use ports::{
        AccountBalance, AccountFill, BoxStream, ConnectionHealth, ExecutionClient, ExecutionEvent,
        OpenOrder, OrderIntent, Position,
    };

    #[derive(Debug, Clone)]
    pub(crate) struct StaticExecutionGateway {
        submit_result: Result<String, HftError>,
        cancel_result: Result<(), HftError>,
        replace_result: Result<OrderId, HftError>,
    }

    impl StaticExecutionGateway {
        pub(crate) fn acknowledged(venue_order_id: impl Into<String>) -> Self {
            let venue_order_id = venue_order_id.into();
            Self {
                submit_result: Ok(venue_order_id),
                cancel_result: Ok(()),
                replace_result: Ok(OrderId("venue-replaced".to_string())),
            }
        }

        pub(crate) fn failed(error: HftError) -> Self {
            Self {
                submit_result: Err(error.clone()),
                cancel_result: Err(error.clone()),
                replace_result: Err(error),
            }
        }

        pub(crate) fn with_cancel_result(mut self, result: Result<(), HftError>) -> Self {
            self.cancel_result = result;
            self
        }

        pub(crate) fn with_replace_result(mut self, result: Result<OrderId, HftError>) -> Self {
            self.replace_result = result;
            self
        }
    }

    #[async_trait]
    impl ExecutionClient for StaticExecutionGateway {
        async fn place_order(&mut self, _intent: OrderIntent) -> Result<OrderId, HftError> {
            self.submit_result.clone().map(OrderId)
        }
        async fn cancel_order(&mut self, _order_id: &OrderId) -> Result<(), HftError> {
            self.cancel_result.clone()
        }
        async fn modify_order(
            &mut self,
            _order_id: &OrderId,
            _new_quantity: Option<hft_core::Quantity>,
            _new_price: Option<hft_core::Price>,
        ) -> Result<OrderId, HftError> {
            self.replace_result.clone()
        }
        async fn execution_stream(&self) -> Result<BoxStream<ExecutionEvent>, HftError> {
            Err(HftError::Config(
                "test execution stream unavailable".to_string(),
            ))
        }
        async fn list_open_orders(&self) -> Result<Vec<OpenOrder>, HftError> {
            Ok(Vec::new())
        }
        async fn list_recent_fills(&self) -> Result<Vec<AccountFill>, HftError> {
            Ok(Vec::new())
        }
        async fn get_balance(&self) -> Result<Vec<AccountBalance>, HftError> {
            Ok(Vec::new())
        }
        async fn get_positions(&self) -> Result<Vec<Position>, HftError> {
            Ok(Vec::new())
        }
        async fn connect(&mut self) -> Result<(), HftError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), HftError> {
            Ok(())
        }
        async fn health(&self) -> ConnectionHealth {
            ConnectionHealth {
                connected: true,
                latency_ms: Some(0.0),
                last_heartbeat: 0,
            }
        }
    }
}
