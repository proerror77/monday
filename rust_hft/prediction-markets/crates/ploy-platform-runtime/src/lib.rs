pub mod bootstrap;
pub mod deployment_control;
pub mod deployments;
pub mod execution_client;
pub mod health_runtime;
pub mod platform;
pub mod proposals;
pub mod runtime_support;
pub mod state_io;
pub mod trade_control;
pub mod trade_submit;
pub mod worker_tick;

pub use bootstrap::apply_loaded_registry_state;
pub use deployment_control::{
    apply_deployment, build_deployment_record, control_deployment, enforce_exposure_limit,
    enforce_order_replacement_exposure, ensure_intent_allowed, set_deployment_max_gross_exposure,
};
pub use deployments::{
    DeploymentRuntime, WorkerLaunchSpec, WorkerStatus, WorkerSupervisor,
    CANONICAL_CONTROL_GENERATION,
};
pub use execution_client::{
    disabled_execution_client, execution_io_error, lock_execution_client, DisabledExecutionClient,
    SharedExecutionClient, MONDAY_EXECUTION_DISABLED,
};
pub use health_runtime::{
    mark_live_runtime_degraded, mark_runtime_healthy, mark_venue_healthy, LiveHealthConfig,
};
pub use platform::{
    health_snapshot, AuditEvent, AuditLog, ControlPlane, DeploymentRecord, DeploymentRegistry,
    HealthSnapshot, SystemService,
};
pub use proposals::{ProposalExecutionPlan, ProposalStore};
pub use runtime_support::{
    build_order_control_response, build_persisted_trading_state_snapshot,
    build_trading_state_snapshot, deployment_state_wire, intent_allowed_while_draining,
    intent_counts_toward_exposure, intent_purpose_from_contract, intent_purpose_wire,
    next_paper_intent_id, next_proposal_id, observed_state_for_desired, order_state_from_wire,
    order_state_wire, restore_persisted_trading_runtime, restore_trading_runtime,
    trade_side_from_wire, trade_side_wire, write_json, PersistedTradingStateSnapshot,
};
pub use state_io::{load_proposal_store, load_registry_records, load_trading_runtimes};
pub use trade_control::{cancel_order, replace_order};
pub use trade_submit::{submit_live_intent, submit_paper_intent};
pub use worker_tick::{
    build_worker_launch_spec, refresh_source_health, tick_workers, WorkerTickConfig,
};

#[cfg(test)]
pub(crate) mod test_support {
    use async_trait::async_trait;
    use hft_core::{HftError, OrderId, Price, Quantity};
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
        pub(crate) fn failed(error: HftError) -> Self {
            Self {
                submit_result: Err(error.clone()),
                cancel_result: Err(error.clone()),
                replace_result: Err(error),
            }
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
            _new_quantity: Option<Quantity>,
            _new_price: Option<Price>,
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
