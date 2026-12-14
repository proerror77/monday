use super::control::ControlCommand;
use super::{ExecutionWorker, ExecutionWorkerConfig};
use crate::execution_queues::WorkerQueues;
use crate::latency_monitor::LatencyMonitor;
use crate::rate_budget::RateBudget;
use crate::telemetry::EngineTelemetry;
use hft_core::{AccountId, HftError, VenueId};
use ports::{
    AccountExecutionAdmission, AccountExecutionEnvironment, ExecutionClient, ExecutionRouter,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::info;

/// Builder for spawning an `ExecutionWorker` with optional router, account routing,
/// admission policies, USD-M capability proofs, and egress rate budgets.
pub struct ExecutionWorkerBuilder {
    config: ExecutionWorkerConfig,
    queues: WorkerQueues,
    execution_clients: Vec<Box<dyn ExecutionClient>>,
    router: Option<Box<dyn ExecutionRouter>>,
    venue_to_client: HashMap<VenueId, usize>,
    strategy_to_client: Option<std::collections::HashMap<String, usize>>,
    account_to_client: std::collections::HashMap<AccountId, usize>,
    account_admissions: std::collections::HashMap<AccountId, AccountExecutionAdmission>,
    account_environments: std::collections::HashMap<AccountId, AccountExecutionEnvironment>,
    binance_usdm_client_indices: HashSet<usize>,
    rate_budget: RateBudget,
    account_egress: HashMap<AccountId, String>,
    telemetry: Option<Arc<EngineTelemetry>>,
    latency_monitor: Option<Arc<LatencyMonitor>>,
}

impl ExecutionWorkerBuilder {
    pub fn new(
        config: ExecutionWorkerConfig,
        queues: WorkerQueues,
        execution_clients: Vec<Box<dyn ExecutionClient>>,
    ) -> Self {
        Self {
            config,
            queues,
            execution_clients,
            router: None,
            venue_to_client: HashMap::new(),
            strategy_to_client: None,
            account_to_client: std::collections::HashMap::new(),
            account_admissions: std::collections::HashMap::new(),
            account_environments: std::collections::HashMap::new(),
            binance_usdm_client_indices: HashSet::new(),
            rate_budget: RateBudget::default(),
            account_egress: HashMap::new(),
            telemetry: None,
            latency_monitor: None,
        }
    }

    pub fn with_router(mut self, router: Box<dyn ExecutionRouter>) -> Self {
        self.router = Some(router);
        self
    }

    pub fn with_venue_to_client(mut self, venue_to_client: HashMap<VenueId, usize>) -> Self {
        self.venue_to_client = venue_to_client;
        self
    }

    pub fn with_strategy_to_client(
        mut self,
        strategy_to_client: Option<std::collections::HashMap<String, usize>>,
    ) -> Self {
        self.strategy_to_client = strategy_to_client;
        self
    }

    pub fn with_account_to_client(
        mut self,
        account_to_client: std::collections::HashMap<AccountId, usize>,
    ) -> Self {
        self.account_to_client = account_to_client;
        self
    }

    pub fn with_account_admissions(
        mut self,
        account_admissions: std::collections::HashMap<AccountId, AccountExecutionAdmission>,
    ) -> Self {
        self.account_admissions = account_admissions;
        self
    }

    pub fn with_account_environments(
        mut self,
        account_environments: std::collections::HashMap<AccountId, AccountExecutionEnvironment>,
    ) -> Self {
        self.account_environments = account_environments;
        self
    }

    pub fn with_binance_usdm_client_indices(mut self, indices: HashSet<usize>) -> Self {
        self.binance_usdm_client_indices = indices;
        self
    }

    pub fn with_rate_budget(
        mut self,
        rate_budget: RateBudget,
        account_egress: HashMap<AccountId, String>,
    ) -> Self {
        self.rate_budget = rate_budget;
        self.account_egress = account_egress;
        self
    }

    pub fn with_telemetry(mut self, telemetry: Arc<EngineTelemetry>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub fn with_latency_monitor(mut self, latency_monitor: Arc<LatencyMonitor>) -> Self {
        self.latency_monitor = Some(latency_monitor);
        self
    }

    pub fn build(self) -> (ExecutionWorker, mpsc::UnboundedSender<ControlCommand>, bool) {
        let (tx, rx) = mpsc::unbounded_channel();
        let has_router = self.router.is_some();
        let mut worker = match self.router {
            Some(router) => ExecutionWorker::new_with_router(
                self.config,
                self.queues,
                self.execution_clients,
                rx,
                router,
                self.venue_to_client,
            ),
            None => {
                let mut worker =
                    ExecutionWorker::new(self.config, self.queues, self.execution_clients, rx);
                worker.venue_to_client = self.venue_to_client;
                worker
            }
        }
        .with_rate_budget(self.rate_budget, self.account_egress);
        if let Some(telemetry) = self.telemetry {
            worker.telemetry = Some(telemetry);
        }
        if let Some(latency_monitor) = self.latency_monitor {
            worker.latency_monitor = latency_monitor;
        }
        worker.binance_usdm_client_indices = self.binance_usdm_client_indices;
        if let Some(map) = self.strategy_to_client {
            worker.strategy_to_client = Some(map.into_iter().collect());
        }
        if !self.account_to_client.is_empty() {
            worker.account_to_client = self.account_to_client.into_iter().collect();
        }
        if !self.account_admissions.is_empty() {
            worker.account_admissions = self.account_admissions.into_iter().collect();
        }
        if !self.account_environments.is_empty() {
            worker.account_environments = self.account_environments.into_iter().collect();
        }
        (worker, tx, has_router)
    }

    pub fn spawn(
        self,
    ) -> (
        tokio::task::JoinHandle<Result<(), HftError>>,
        mpsc::UnboundedSender<ControlCommand>,
    ) {
        let worker_name = self.config.name.clone();
        let (worker, tx, has_router) = self.build();
        let handle = tokio::spawn(async move {
            if has_router {
                info!("执行 Worker {} 任务启动 (带路由器)", worker_name);
            } else {
                info!("执行 Worker {} 任务启动", worker_name);
            }
            worker.run().await
        });
        (handle, tx)
    }
}

/// 保留舊接口，沒有控制通道
pub fn spawn_execution_worker(
    config: ExecutionWorkerConfig,
    queues: WorkerQueues,
    execution_clients: Vec<Box<dyn ExecutionClient>>,
) -> tokio::task::JoinHandle<Result<(), HftError>> {
    ExecutionWorkerBuilder::new(config, queues, execution_clients)
        .spawn()
        .0
}
