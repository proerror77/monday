use super::types::*;
use super::*;
use crate::rate_budget::RateBudgetOperation;
use hft_core::{
    now_micros, AccountCapability, OrderType, Price, ProductType, Quantity, Side, Symbol,
    TimeInForce,
};
use ports::{
    AccountBalance, AccountExternalReadback, AccountReadbackState, AssetInventoryCapability,
    BoxStream, ConnectionHealth, ExecutionEvent, HftResult, OpenOrder, OrderIntent,
};
use std::sync::Mutex as StdMutex;
use tokio::sync::oneshot;

mod admission;
mod control_reconcile;
mod streams;
mod submission;

#[derive(Clone, Copy)]
pub(super) enum TestPlacementFailure {
    NotAttempted,
    Rejected,
}

#[derive(Default)]
pub(super) struct MockExecutionState {
    pub(super) placed: Vec<Symbol>,
    pub(super) placement_failure: Option<TestPlacementFailure>,
    pub(super) placed_accounts: Vec<Option<AccountId>>,
    pub(super) canceled: Vec<OrderId>,
    pub(super) open_orders: Vec<OpenOrder>,
    pub(super) balances: Vec<AccountBalance>,
    pub(super) balance_reads: usize,
    pub(super) authoritative_readback: bool,
    pub(super) spot_inventory: bool,
    pub(super) healthy: Option<bool>,
    pub(super) last_heartbeat: Option<u64>,
    pub(super) heartbeat_after_first_place: Option<u64>,
    pub(super) finite_stream: bool,
    pub(super) disconnect_on_first_place: Option<mpsc::UnboundedSender<ExecutionEvent>>,
    pub(super) modify_error: bool,
    pub(super) simulated: bool,
    pub(super) usdm_capability: bool,
}

pub(super) struct MockExecutionClient {
    pub(super) state: Arc<StdMutex<MockExecutionState>>,
    pub(super) place_error: bool,
    pub(super) list_error: bool,
    pub(super) cancel_error: bool,
}

#[async_trait::async_trait]
impl ExecutionClient for MockExecutionClient {
    async fn place_order(&mut self, intent: OrderIntent) -> HftResult<OrderId> {
        let disconnect = {
            let mut state = self.state.lock().unwrap();
            state.placed.push(intent.symbol);
            if state.placed.len() == 1 {
                if let Some(heartbeat) = state.heartbeat_after_first_place {
                    state.last_heartbeat = Some(heartbeat);
                }
            }
            (state.placed.len() == 1)
                .then(|| state.disconnect_on_first_place.clone())
                .flatten()
        };
        if let Some(disconnect) = disconnect {
            let _ = disconnect.send(ExecutionEvent::ConnectionStatus {
                connected: false,
                timestamp: now_micros(),
            });
        }
        match self.state.lock().unwrap().placement_failure {
            Some(TestPlacementFailure::NotAttempted) => Err(HftError::SubmissionNotAttempted(
                "adapter rejected before venue submission".into(),
            )),
            Some(TestPlacementFailure::Rejected) => Err(HftError::Exchange(
                "venue rejected the submitted request".into(),
            )),
            None if self.place_error => {
                Err(HftError::Network("submission outcome unknown".to_string()))
            }
            None => Ok(OrderId("placed".to_string())),
        }
    }

    async fn place_order_envelope(&mut self, envelope: &OrderIntentEnvelope) -> HftResult<OrderId> {
        self.state
            .lock()
            .unwrap()
            .placed_accounts
            .push(envelope.account_id.clone());
        self.place_order(envelope.intent.clone()).await
    }

    async fn cancel_order(&mut self, order_id: &OrderId) -> HftResult<()> {
        self.state.lock().unwrap().canceled.push(order_id.clone());
        if self.cancel_error {
            Err(HftError::Network("cancel outcome unknown".to_string()))
        } else {
            Ok(())
        }
    }

    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        _new_quantity: Option<Quantity>,
        _new_price: Option<Price>,
    ) -> HftResult<OrderId> {
        if self.state.lock().unwrap().modify_error {
            Err(HftError::Execution(
                "amend reconciliation required".to_string(),
            ))
        } else {
            Ok(order_id.clone())
        }
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        Ok(Box::pin(futures::stream::empty()))
    }

    fn execution_stream_may_complete(&self) -> bool {
        self.state.lock().unwrap().finite_stream
    }

    fn is_simulated_execution(&self) -> bool {
        self.state.lock().unwrap().simulated
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        if self.list_error {
            Err(HftError::Network("open-order snapshot failed".to_string()))
        } else {
            Ok(self.state.lock().unwrap().open_orders.clone())
        }
    }

    fn asset_inventory_capability(&self) -> AssetInventoryCapability {
        let state = self.state.lock().unwrap();
        if state.usdm_capability || state.authoritative_readback {
            return AssetInventoryCapability::PositionSnapshotRequired;
        }
        if state.spot_inventory {
            AssetInventoryCapability::AuthoritativeAssetInventory {
                product_type: hft_core::ProductType::Spot,
            }
        } else {
            AssetInventoryCapability::Unsupported
        }
    }

    async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
        let mut state = self.state.lock().unwrap();
        state.balance_reads += 1;
        Ok(state.balances.clone())
    }

    fn supports_position_snapshot(&self) -> bool {
        self.state.lock().unwrap().authoritative_readback
    }

    async fn get_positions(&self) -> HftResult<Vec<ports::Position>> {
        if self.state.lock().unwrap().authoritative_readback {
            Ok(Vec::new())
        } else {
            Err(HftError::Execution("position readback unavailable".into()))
        }
    }

    fn supports_recent_fills_snapshot(&self) -> bool {
        self.state.lock().unwrap().authoritative_readback
    }

    async fn list_recent_fills(&self) -> HftResult<Vec<ports::AccountFill>> {
        if self.state.lock().unwrap().authoritative_readback {
            Ok(Vec::new())
        } else {
            Err(HftError::Execution(
                "recent fill readback unavailable".into(),
            ))
        }
    }

    async fn connect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn health(&self) -> ConnectionHealth {
        let state = self.state.lock().unwrap();
        ConnectionHealth {
            connected: state.healthy.unwrap_or(true),
            latency_ms: None,
            last_heartbeat: state.last_heartbeat.unwrap_or_else(now_micros),
        }
    }
}

#[allow(dead_code)]
pub(super) fn create_test_intent(symbol: &str) -> OrderIntent {
    OrderIntent {
        symbol: Symbol::new(symbol),
        asset_class: hft_core::AssetClass::Crypto,
        product_type: hft_core::ProductType::Spot,
        compliance_context: hft_core::ComplianceContext::default(),
        side: Side::Buy,
        order_type: OrderType::Market,
        quantity: Quantity::from_f64(1.0).unwrap(),
        price: Some(Price::from_f64(100.0).unwrap()),
        time_in_force: TimeInForce::IOC,
        strategy_id: "test".to_string(),
        target_venue: None,
    }
}

pub(super) fn ready_spot_admission(
    account_id: AccountId,
    venue: VenueId,
) -> AccountExecutionAdmission {
    AccountExecutionAdmission {
        account_id,
        venue,
        product_type: ProductType::Spot,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref:test-account".to_string(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances: vec![AccountBalance {
                asset: "USDT".to_string(),
                available: rust_decimal::Decimal::from(1_000),
                frozen: rust_decimal::Decimal::ZERO,
                total: rust_decimal::Decimal::from(1_000),
                usd_value: Some(rust_decimal::Decimal::from(1_000)),
            }],
            capability: AccountCapability {
                can_trade_crypto_spot: true,
                can_trade_tokenized_securities: false,
                can_trade_brokerage_equities: false,
                jurisdiction: Some("test".to_string()),
                kyc_level: Some("test".to_string()),
            },
            regional_compliance_attestation_id: "compliance-test-receipt".to_string(),
            receipt_id: "account-test-receipt".to_string(),
            evidence_digest: "sha256:test".to_string(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: rust_decimal::Decimal::from(1_000_000),
        max_open_orders: 10,
        kill_switch_active: false,
        ready: true,
    }
}

pub(super) fn bind_ready_spot_admission(
    worker: &mut ExecutionWorker,
    account_id: AccountId,
    client_idx: usize,
    venue: VenueId,
) {
    bind_test_rate_budget(worker, &account_id, venue, ProductType::Spot);
    worker.venue_to_client.insert(venue, client_idx);
    worker
        .account_to_client
        .insert(account_id.clone(), client_idx);
    worker
        .account_environments
        .insert(account_id.clone(), AccountExecutionEnvironment::Testnet);
    worker.account_admissions.insert(
        account_id.clone(),
        ready_spot_admission(account_id.clone(), venue),
    );
    worker
        .reconciled_open_order_ids
        .entry(account_id)
        .or_default();
}

pub(super) fn ready_usdm_admission(
    account_id: AccountId,
    venue: VenueId,
) -> AccountExecutionAdmission {
    let mut admission = ready_spot_admission(account_id, venue);
    admission.product_type = ProductType::Perp;
    admission
}

pub(super) fn bind_ready_usdm_admission(
    worker: &mut ExecutionWorker,
    account_id: AccountId,
    client_idx: usize,
    venue: VenueId,
) {
    bind_test_rate_budget(worker, &account_id, venue, ProductType::Perp);
    worker.venue_to_client.insert(venue, client_idx);
    worker
        .account_to_client
        .insert(account_id.clone(), client_idx);
    worker
        .account_environments
        .insert(account_id.clone(), AccountExecutionEnvironment::Testnet);
    worker.account_admissions.insert(
        account_id.clone(),
        ready_usdm_admission(account_id.clone(), venue),
    );
    worker
        .reconciled_open_order_ids
        .entry(account_id)
        .or_default();
}

pub(super) fn test_rate_budget_specs(
    account: &AccountId,
    egress: &str,
    venue: VenueId,
    product: ProductType,
    account_quota: u32,
    egress_quota: u32,
) -> Vec<crate::rate_budget::RateBudgetSpec> {
    use crate::rate_budget::{RateBudgetKey, RateBudgetScope, RateBudgetSpec};
    [
        (RateBudgetScope::Account(account.clone()), account_quota),
        (RateBudgetScope::Egress(egress.to_string()), egress_quota),
    ]
    .into_iter()
    .map(|(scope, max_requests)| RateBudgetSpec {
        key: RateBudgetKey {
            venue,
            product,
            operation: RateBudgetOperation::NewOrder,
            scope,
        },
        max_requests,
        refill_interval: Duration::from_secs(3600),
    })
    .collect()
}

pub(super) fn bind_test_rate_budget(
    worker: &mut ExecutionWorker,
    account: &AccountId,
    venue: VenueId,
    product: ProductType,
) {
    let egress = format!("test-egress:{}", account.0);
    for spec in test_rate_budget_specs(account, &egress, venue, product, 1000, 1000) {
        worker.rate_budget.add(spec).expect("test rate budget");
    }
    worker.account_egress.insert(account.clone(), egress);
}

pub(super) async fn reject_unqualified_usdm_intent(
    venue: VenueId,
    mark_as_usdm: bool,
    has_position_snapshot_capability: bool,
) -> Vec<ExecutionEvent> {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        usdm_capability: has_position_snapshot_capability,
        ..Default::default()
    }));
    let client = MockExecutionClient {
        state: Arc::clone(&state),
        place_error: false,
        list_error: false,
        cancel_error: false,
    };
    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let account_id = AccountId("usdm-negative-case".to_string());
    let mut intent = create_test_intent("BTCUSDT");
    intent.product_type = ProductType::Perp;
    intent.target_venue = Some(venue);
    intent.order_type = OrderType::Limit;
    intent.time_in_force = TimeInForce::GTC;
    engine_queues
        .send_intent(account_id.clone(), intent)
        .expect("queue USD-M intent");
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
        control_rx,
    );
    bind_ready_usdm_admission(&mut worker, account_id, 0, venue);
    if mark_as_usdm {
        worker.binance_usdm_client_indices.insert(0);
    }
    let mut queued = worker.queues.receive_envelopes();
    worker.process_order_intents(&mut queued).await;

    assert!(state.lock().unwrap().placed.is_empty());
    let mut events = Vec::new();
    engine_queues.receive_events_into(&mut events);
    events
}

pub(super) fn pause_readback_fixture() -> (
    Arc<tokio::sync::Mutex<crate::Engine>>,
    ExecutionWorker,
    Arc<StdMutex<MockExecutionState>>,
    crate::ExecutionControlHandle,
) {
    let state = Arc::new(StdMutex::new(MockExecutionState {
        simulated: true,
        authoritative_readback: true,
        balances: vec![AccountBalance {
            asset: "USD".into(),
            available: rust_decimal::Decimal::from(1000),
            frozen: rust_decimal::Decimal::ZERO,
            total: rust_decimal::Decimal::from(1000),
            usd_value: Some(rust_decimal::Decimal::from(1000)),
        }],
        ..Default::default()
    }));
    // Five rounds to eight ring slots, seven usable. Six reports therefore exceed
    // both the configured capacity and one batch while fitting before the pause ACK.
    let (engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig {
            intent_queue_capacity: 8,
            event_queue_capacity: 5,
            batch_size: 2,
        });
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let mut engine = crate::Engine::new(crate::EngineConfig {
        intent_max_latency_us: 60_000_000,
        ..Default::default()
    });
    engine.set_account_ledger(crate::AccountLedger::with_cash_balance(
        rust_decimal::Decimal::from(1000),
    ));
    engine.set_execution_queues(engine_queues);
    engine.set_execution_control_sender(control_tx.clone());
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::MOCK,
        ports::ExecutionPriceProtection::VenueQuote,
    )]));
    let engine = Arc::new(tokio::sync::Mutex::new(engine));
    let control = crate::ExecutionControlHandle::new(engine.clone(), Some(control_tx), true);
    let mut worker = ExecutionWorker::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(MockExecutionClient {
            state: state.clone(),
            place_error: false,
            list_error: false,
            cancel_error: false,
        })],
        control_rx,
    );
    worker.venue_to_client.insert(VenueId::MOCK, 0);
    worker
        .account_to_client
        .insert(AccountId("simulated-venue:99".into()), 0);
    (engine, worker, state, control)
}

pub(super) fn pause_readback_intent(client_id: &str) -> OrderIntentEnvelope {
    let mut intent = create_test_intent("BTCUSDT");
    intent.order_type = OrderType::Limit;
    intent.price = Some(Price(rust_decimal::Decimal::from(60)));
    intent.target_venue = Some(VenueId::MOCK);
    let mut envelope = OrderIntentEnvelope::new(
        intent,
        ports::OrderIntentLifecycle::new(now_micros(), u64::MAX),
    )
    .with_account_id(AccountId("simulated-venue:99".into()));
    envelope.client_order_id = client_id.into();
    envelope
}

pub(super) async fn drive_pause_readback_worker(
    mut worker: ExecutionWorker,
    engine: Arc<tokio::sync::Mutex<crate::Engine>>,
    queued_at_snapshot: Arc<std::sync::atomic::AtomicUsize>,
    mut stop: oneshot::Receiver<()>,
) -> ExecutionWorker {
    loop {
        tokio::select! {
            _ = &mut stop => return worker,
            command = worker.control_rx.recv() => {
                let Some(command) = command else { return worker };
                if let ControlCommand::Reconcile {
                    include_balances, include_positions, include_recent_fills, ..
                } = &command {
                    assert!(*include_balances && *include_positions && *include_recent_fills);
                    let queued_count = engine
                        .lock()
                        .await
                        .ledger_view()
                        .open_orders()
                        .iter()
                        .filter(|ord| ord.order_id.is_none())
                        .count();
                    queued_at_snapshot.store(
                        queued_count,
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
                worker.handle_control_command(command).await;
            }
        }
    }
}

#[test]
fn worker_spin_wait_wakes_on_intent_flag_queued_intent_and_control_command() {
    use std::sync::atomic::Ordering;

    let (mut engine_queues, worker_queues) =
        crate::create_execution_queues(crate::ExecutionQueueConfig::default());
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let config = ExecutionWorkerConfig {
        spin_wait_us: 200,
        ..Default::default()
    };
    let mut worker = ExecutionWorker::new(config, worker_queues, Vec::new(), control_rx);
    let wakeup_flag = worker.queues.intent_wakeup_flag();

    // 1. Pre-signaled wakeup flag clears and wakes immediately without waiting for budget.
    wakeup_flag.store(true, Ordering::Release);
    assert!(worker.spin_wait_for_intent_or_control(&wakeup_flag));
    assert!(!wakeup_flag.load(Ordering::Acquire));

    // 2. Queued intent via EngineQueues sets wakeup_flag and wakes immediately.
    let intent = create_test_intent("BTCUSDT");
    engine_queues
        .send_intent(AccountId("acct-spin".to_string()), intent)
        .expect("queue intent");
    assert!(wakeup_flag.load(Ordering::Acquire));
    assert!(worker.spin_wait_for_intent_or_control(&wakeup_flag));
    assert!(worker.queues.has_pending_intents());
    let drained = worker.queues.receive_envelopes();
    assert_eq!(drained.len(), 1);

    // 3. Pending control command wakes immediately even when no intent is queued.
    let (reply_tx, _reply_rx) = oneshot::channel();
    control_tx
        .send(ControlCommand::SetIntake {
            enabled: true,
            reply: reply_tx,
        })
        .expect("send control");
    assert!(worker.spin_wait_for_intent_or_control(&wakeup_flag));
}
