//! End-to-end tests for P0-3 OMS hardening, unified VenueExecutionCapabilities,
//! and semantic SubmitRejectPolicy escalation across ExecutionWorker, Engine,
//! AccountLedger, and DefaultRiskManager.

use async_trait::async_trait;
use engine::execution_worker::{
    CancelScope, ControlCommand, ExecutionWorkerBuilder, ExecutionWorkerConfig,
};
use engine::{
    create_execution_queues, AccountLedger, Engine, EngineConfig, ExecutionQueueConfig,
    LedgerOrderState, TradingMode,
};
use futures::stream;
use hft_core::{
    now_micros, AccountId, HftError, OrderId, OrderType, Price, Quantity, Side, Symbol,
    TimeInForce, Timestamp, VenueId,
};
use ports::{
    AccountBalance, AccountView, BoxStream, CancelRejectKind, ExecutionClient, ExecutionEvent,
    ExecutionPriceProtection, LedgerReadView, MarketEvent, OpenOrder, OrderIntent,
    OrderIntentEnvelope, OrderIntentLifecycle, OrderIntentSpec, Strategy,
    VenueExecutionCapabilities,
};
use risk::{DefaultRiskManager, PreTradeRiskConfig, ProjectedExposureRiskManager, RiskClock};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::mpsc;

#[derive(Clone)]
struct TestClock(Arc<AtomicU64>);

impl TestClock {
    fn new(ts: Timestamp) -> Self {
        Self(Arc::new(AtomicU64::new(ts)))
    }

    fn set(&self, ts: Timestamp) {
        self.0.store(ts, Ordering::SeqCst);
    }
}

impl RiskClock for TestClock {
    fn now_us(&self) -> Timestamp {
        self.0.load(Ordering::SeqCst)
    }
}

struct CancelQueueStrategy {
    pending_cancels: Arc<StdMutex<Vec<OrderId>>>,
}

impl Strategy for CancelQueueStrategy {
    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn observe_execution_state_with_ledger(
        &mut self,
        _event: &ExecutionEvent,
        _ledger: &dyn LedgerReadView,
    ) {
    }

    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut *self.pending_cancels.lock().unwrap())
    }

    fn name(&self) -> &str {
        "p0-3-cancel-e2e"
    }
}

struct ConfigurableCancelClient {
    venue: VenueId,
    cancel_results: Arc<StdMutex<Vec<Result<(), HftError>>>>,
    cancel_calls: Arc<StdMutex<Vec<OrderId>>>,
    stream_rx: StdMutex<Option<mpsc::Receiver<Result<ExecutionEvent, HftError>>>>,
    submitted_counter: u64,
}

impl ConfigurableCancelClient {
    fn new(
        venue: VenueId,
        cancel_results: Vec<Result<(), HftError>>,
    ) -> (Self, mpsc::Sender<Result<ExecutionEvent, HftError>>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Self {
                venue,
                cancel_results: Arc::new(StdMutex::new(cancel_results)),
                cancel_calls: Arc::new(StdMutex::new(Vec::new())),
                stream_rx: StdMutex::new(Some(rx)),
                submitted_counter: 0,
            },
            tx,
        )
    }
}

#[async_trait]
impl ExecutionClient for ConfigurableCancelClient {
    async fn place_order(&mut self, _intent: OrderIntent) -> Result<OrderId, HftError> {
        self.submitted_counter += 1;
        Ok(OrderId(format!("venue-ord-{}", self.submitted_counter)))
    }

    async fn place_order_envelope(
        &mut self,
        envelope: &OrderIntentEnvelope,
    ) -> Result<OrderId, HftError> {
        self.place_order(envelope.intent.clone()).await
    }

    async fn cancel_order(&mut self, order_id: &OrderId) -> Result<(), HftError> {
        self.cancel_calls.lock().unwrap().push(order_id.clone());
        let mut results = self.cancel_results.lock().unwrap();
        if results.is_empty() {
            Ok(())
        } else {
            results.remove(0)
        }
    }

    async fn modify_order(
        &mut self,
        order_id: &OrderId,
        _new_quantity: Option<Quantity>,
        _new_price: Option<Price>,
    ) -> Result<OrderId, HftError> {
        Ok(order_id.clone())
    }

    async fn execution_stream(&self) -> Result<BoxStream<ExecutionEvent>, HftError> {
        let rx = self.stream_rx.lock().unwrap().take();
        match rx {
            Some(rx) => Ok(Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }))),
            None => Ok(Box::pin(stream::pending())),
        }
    }

    async fn list_open_orders(&self) -> Result<Vec<OpenOrder>, HftError> {
        Ok(Vec::new())
    }

    async fn get_balance(&self) -> Result<Vec<AccountBalance>, HftError> {
        Ok(Vec::new())
    }

    async fn connect(&mut self) -> Result<(), HftError> {
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), HftError> {
        Ok(())
    }

    async fn health(&self) -> ports::ConnectionHealth {
        ports::ConnectionHealth {
            connected: true,
            latency_ms: Some(1.0),
            last_heartbeat: now_micros(),
        }
    }

    fn is_simulated_execution(&self) -> bool {
        true
    }

    fn price_protection(&self) -> ExecutionPriceProtection {
        ExecutionPriceProtection::VenueQuote
    }

    fn execution_capabilities(&self) -> VenueExecutionCapabilities {
        VenueExecutionCapabilities::for_venue(self.venue)
    }
}

fn make_envelope(
    symbol: &str,
    side: Side,
    venue: VenueId,
    tif: TimeInForce,
    now_us: Timestamp,
) -> OrderIntentEnvelope {
    let mut intent = OrderIntent::crypto_spot(
        OrderIntentSpec {
            symbol: Symbol::new(symbol),
            side,
            quantity: Quantity(Decimal::ONE),
            order_type: OrderType::Limit,
            price: Some(Price(Decimal::from(100))),
            time_in_force: tif,
            strategy_id: "p0-3-cancel-e2e".into(),
        },
        Some(venue),
    );
    if matches!(venue, VenueId::BYBIT_LINEAR | VenueId::BINANCE_FUTURES) {
        intent.product_type = hft_core::ProductType::Perp;
    }
    OrderIntentEnvelope::new(intent, OrderIntentLifecycle::new(now_us, u64::MAX))
        .with_account_id(AccountId("acct-1".into()))
}

fn build_risk_engine_with_clock(
    clock: TestClock,
    venue: VenueId,
) -> (Engine, engine::WorkerQueues) {
    let mut engine = Engine::new(EngineConfig {
        ingestion: engine::dataflow::IngestionConfig {
            stale_threshold_us: 60_000_000,
            ..Default::default()
        },
        intent_max_latency_us: 60_000_000,
        ..Default::default()
    });
    let risk_cfg = PreTradeRiskConfig {
        max_position_per_symbol: Quantity(Decimal::from(100)),
        max_global_notional: Decimal::from(100_000),
        max_orders_per_second: 100,
        order_cooldown_ms: 0,
        global_order_cooldown_ms: 0,
        failed_order_penalty_ms: 0,
        staleness_threshold_us: 60_000_000,
        max_daily_loss: Decimal::from(10_000),
        max_drawdown_pct: 50.0,
        aggressive_mode: true,
        ..Default::default()
    };
    let base = DefaultRiskManager::with_clock(risk_cfg, clock);
    engine.register_risk_manager_boxed(Box::new(ProjectedExposureRiskManager::new(
        Box::new(base),
        Decimal::from(100),
        Decimal::from(100_000),
    )));
    engine
        .set_intent_execution_limits(
            Some(100),
            Some(Decimal::from(100_000)),
            Some(Decimal::from(100)),
        )
        .expect("set execution limits");
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(50_000)));
    engine.set_execution_price_protection(HashMap::from([(
        venue,
        ExecutionPriceProtection::VenueQuote,
    )]));
    let (engine_queues, worker_queues) = create_execution_queues(ExecutionQueueConfig {
        intent_queue_capacity: 64,
        event_queue_capacity: 64,
        ..Default::default()
    });
    engine.set_execution_queues(engine_queues);
    (engine, worker_queues)
}

#[tokio::test]
async fn cancel_rejected_already_filled_transitions_to_pending_fill_and_settles_deterministically()
{
    let t0 = now_micros();
    let clock = TestClock::new(t0);
    let (mut engine, worker_queues) =
        build_risk_engine_with_clock(clock.clone(), VenueId::BYBIT_LINEAR);
    let pending_cancels = Arc::new(StdMutex::new(Vec::new()));
    engine.register_strategy(CancelQueueStrategy {
        pending_cancels: Arc::clone(&pending_cancels),
    });
    let mut exec_rx = engine.subscribe_execution_events();

    let (client, stream_tx) = ConfigurableCancelClient::new(
        VenueId::BYBIT_LINEAR,
        vec![Err(HftError::OrderNotFound(
            "Bybit 110001 order not exists".into(),
        ))],
    );
    let cancel_calls = Arc::clone(&client.cancel_calls);
    let (worker_task, ctrl_tx) = ExecutionWorkerBuilder::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
    )
    .with_venue_to_client(HashMap::from([(VenueId::BYBIT_LINEAR, 0)]))
    .with_account_to_client(HashMap::from([(AccountId("acct-1".into()), 0)]))
    .spawn();
    engine.set_execution_control_sender(ctrl_tx.clone());

    // Submit and bind OrderNew via ExecutionWorker.
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "BTCUSDT",
                Side::Buy,
                VenueId::BYBIT_LINEAR,
                TimeInForce::GTC,
                t0,
            ),
            t0,
            None,
        )
        .expect("intent admitted");

    let order_id = OrderId("venue-ord-1".into());
    for _ in 0..80 {
        engine.tick().unwrap();
        if engine.account_ledger().order_by_id(&order_id).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        engine.account_ledger().order_by_id(&order_id).is_some(),
        "worker must emit OrderNew binding venue-ord-1; orders={:?}",
        engine.account_ledger().export_checkpoint().orders
    );

    // Queue duplicate strategy cancel requests on next execution event (OrderAck):
    // Engine::dispatch_strategy_cancel_requests must deduplicate to 1 in-flight cancel,
    // transition Accepted -> CancelPending, and ExecutionWorker must emit CancelRejected.
    pending_cancels
        .lock()
        .unwrap()
        .extend([order_id.clone(), order_id.clone()]);
    stream_tx
        .try_send(Ok(ExecutionEvent::OrderAck {
            order_id: order_id.clone(),
            timestamp: t0 + 500,
        }))
        .unwrap();

    for _ in 0..80 {
        engine.tick().unwrap();
        if engine
            .account_ledger()
            .order_by_id(&order_id)
            .is_some_and(|o| o.state == LedgerOrderState::PendingFill)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    assert_eq!(
        cancel_calls.lock().unwrap().len(),
        1,
        "duplicate cancel requests must collapse to 1 in-flight cancel"
    );
    let ord = engine.account_ledger().order_by_id(&order_id).unwrap();
    assert_eq!(ord.state, LedgerOrderState::PendingFill);
    assert!(
        ord.state.is_open(),
        "PendingFill MUST preserve open risk exposure"
    );
    let snap = engine.telemetry().counters.snapshot();
    assert_eq!(snap.cancel_rejected_count, 1);
    assert_eq!(snap.pending_fill_transitions, 1);

    // Late Fill settles PendingFill -> Filled and emits OrderCompleted with deterministic fill timestamp.
    let fill_ts = 9_876_543_210_u64;
    stream_tx
        .try_send(Ok(ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::ONE),
            fill_id: "late-fill-1".into(),
            timestamp: fill_ts,
        }))
        .unwrap();

    for _ in 0..80 {
        engine.tick().unwrap();
        if engine
            .account_ledger()
            .order_by_id(&order_id)
            .is_some_and(|o| o.state == LedgerOrderState::Filled)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let ord_after = engine.account_ledger().order_by_id(&order_id).unwrap();
    assert_eq!(ord_after.state, LedgerOrderState::Filled);

    let mut completed_ts = None;
    while let Ok(ev) = exec_rx.try_recv() {
        if let ExecutionEvent::OrderCompleted {
            order_id: cid,
            timestamp,
            ..
        } = ev
        {
            if cid == order_id {
                completed_ts = Some(timestamp);
            }
        }
    }
    assert_eq!(
        completed_ts,
        Some(fill_ts),
        "OrderCompleted timestamp must match triggering Fill timestamp deterministically"
    );

    drop(ctrl_tx);
    worker_task.abort();
    let _ = worker_task.await;
}

#[tokio::test]
async fn cancel_rejected_transient_rolls_back_to_accepted_and_allows_retry() {
    let t0 = now_micros();
    let clock = TestClock::new(t0);
    let (mut engine, worker_queues) = build_risk_engine_with_clock(clock, VenueId::BINANCE_FUTURES);
    let pending_cancels = Arc::new(StdMutex::new(Vec::new()));
    engine.register_strategy(CancelQueueStrategy {
        pending_cancels: Arc::clone(&pending_cancels),
    });

    let (client, stream_tx) = ConfigurableCancelClient::new(
        VenueId::BINANCE_FUTURES,
        vec![
            Err(HftError::RateLimit("429 too many requests".into())),
            Ok(()),
        ],
    );
    let cancel_calls = Arc::clone(&client.cancel_calls);
    let (worker_task, ctrl_tx) = ExecutionWorkerBuilder::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(client)],
    )
    .with_venue_to_client(HashMap::from([(VenueId::BINANCE_FUTURES, 0)]))
    .with_account_to_client(HashMap::from([(AccountId("acct-1".into()), 0)]))
    .spawn();
    engine.set_execution_control_sender(ctrl_tx.clone());

    engine
        .submit_order_intent_envelope(
            make_envelope(
                "ETHUSDT",
                Side::Sell,
                VenueId::BINANCE_FUTURES,
                TimeInForce::GTC,
                t0,
            ),
            t0,
            None,
        )
        .unwrap();

    let order_id = OrderId("venue-ord-1".into());
    for _ in 0..80 {
        engine.tick().unwrap();
        if engine.account_ledger().order_by_id(&order_id).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        engine.account_ledger().order_by_id(&order_id).is_some(),
        "OrderNew must bind venue-ord-1"
    );

    // First cancel via strategy fails transiently -> CancelRejected(TransientOrRateLimit) -> Accepted.
    pending_cancels.lock().unwrap().push(order_id.clone());
    stream_tx
        .try_send(Ok(ExecutionEvent::OrderAck {
            order_id: order_id.clone(),
            timestamp: t0 + 1_000,
        }))
        .unwrap();

    for _ in 0..80 {
        engine.tick().unwrap();
        if engine.telemetry().counters.snapshot().cancel_rejected_count == 1
            && engine
                .account_ledger()
                .order_by_id(&order_id)
                .is_some_and(|o| o.state == LedgerOrderState::Accepted)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&order_id)
            .unwrap()
            .state,
        LedgerOrderState::Accepted,
        "Transient CancelRejected must roll CancelPending back to Accepted"
    );
    assert_eq!(
        engine.telemetry().counters.snapshot().cancel_rejected_count,
        1
    );
    assert_eq!(
        engine
            .telemetry()
            .counters
            .snapshot()
            .pending_fill_transitions,
        0
    );

    // Retry cancel via strategy MUST succeed now (state rolled back to Accepted and worker cleared in_flight_cancels).
    pending_cancels.lock().unwrap().push(order_id.clone());
    stream_tx
        .try_send(Ok(ExecutionEvent::OrderAck {
            order_id: order_id.clone(),
            timestamp: t0 + 2_000,
        }))
        .unwrap();

    for _ in 0..80 {
        engine.tick().unwrap();
        if cancel_calls.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(cancel_calls.lock().unwrap().len(), 2);

    drop(ctrl_tx);
    worker_task.abort();
    let _ = worker_task.await;
}

#[tokio::test]
async fn submit_reject_policy_expected_cooldown_is_scoped_and_fatal_triggers_cancel_all_pause() {
    let t0 = 5_000_000_000_u64;
    let clock = TestClock::new(t0);
    let (mut engine, mut worker) =
        build_risk_engine_with_clock(clock.clone(), VenueId::BYBIT_LINEAR);
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);

    // Place a resting open order on SOLUSDT so we can prove Fatal halt cancels it.
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "SOLUSDT",
                Side::Buy,
                VenueId::BYBIT_LINEAR,
                TimeInForce::GTC,
                t0,
            ),
            t0,
            None,
        )
        .unwrap();
    let resting_env = worker.receive_envelopes().pop().unwrap();
    let resting_oid = OrderId("sol-resting-1".into());
    worker
        .send_event(ExecutionEvent::OrderNew {
            order_id: resting_oid.clone(),
            client_order_id: Some(resting_env.client_order_id),
            account_id: resting_env.account_id,
            symbol: resting_env.intent.symbol,
            side: resting_env.intent.side,
            quantity: resting_env.intent.quantity,
            requested_price: resting_env.intent.price,
            arrival_price: resting_env.intent.price,
            timestamp: t0,
            venue: resting_env.intent.target_venue,
            strategy_id: resting_env.intent.strategy_id,
        })
        .unwrap();
    engine.tick().unwrap();

    // 4 Expected rejects + 1 accepted OrderNew resets streak -> must NOT trigger cooldown.
    for i in 0..4_u64 {
        let ts = t0 + i * 1_000;
        clock.set(ts);
        engine
            .submit_order_intent_envelope(
                make_envelope(
                    "BTCUSDT",
                    Side::Buy,
                    VenueId::BYBIT_LINEAR,
                    TimeInForce::PostOnly,
                    ts,
                ),
                ts,
                None,
            )
            .unwrap();
        let env = worker.receive_envelopes().pop().expect("queued envelope");
        worker
            .reject_unsent_intent(
                &env.client_order_id,
                "PostOnly order would immediately match (GTX)",
            )
            .await;
        engine.tick().unwrap();
    }
    assert_eq!(
        engine
            .telemetry()
            .counters
            .snapshot()
            .expected_reject_cooldowns,
        0
    );

    // Confirmed venue OrderAck (after OrderNew) on (BYBIT_LINEAR, BTCUSDT, Buy) resets the streak.
    clock.set(t0 + 5_000);
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "BTCUSDT",
                Side::Buy,
                VenueId::BYBIT_LINEAR,
                TimeInForce::GTC,
                t0 + 5_000,
            ),
            t0 + 5_000,
            None,
        )
        .unwrap();
    let ok_env = worker.receive_envelopes().pop().unwrap();
    let ok_oid = OrderId("btc-ok-1".into());
    worker
        .send_event(ExecutionEvent::OrderNew {
            order_id: ok_oid.clone(),
            client_order_id: Some(ok_env.client_order_id),
            account_id: ok_env.account_id,
            symbol: ok_env.intent.symbol,
            side: ok_env.intent.side,
            quantity: ok_env.intent.quantity,
            requested_price: ok_env.intent.price,
            arrival_price: ok_env.intent.price,
            timestamp: t0 + 5_000,
            venue: ok_env.intent.target_venue,
            strategy_id: ok_env.intent.strategy_id,
        })
        .unwrap();
    worker
        .send_event(ExecutionEvent::OrderAck {
            order_id: ok_oid.clone(),
            timestamp: t0 + 5_500,
        })
        .unwrap();
    worker
        .send_event(ExecutionEvent::OrderCanceled {
            order_id: ok_oid,
            timestamp: t0 + 6_000,
        })
        .unwrap();
    engine.tick().unwrap();

    // Now 5 consecutive Expected rejects on (BYBIT_LINEAR, BTCUSDT, Buy) trigger 60s scoped cooldown.
    for i in 0..5_u64 {
        let ts = t0 + 10_000 + i * 1_000;
        clock.set(ts);
        engine
            .submit_order_intent_envelope(
                make_envelope(
                    "BTCUSDT",
                    Side::Buy,
                    VenueId::BYBIT_LINEAR,
                    TimeInForce::PostOnly,
                    ts,
                ),
                ts,
                None,
            )
            .unwrap();
        let env = worker.receive_envelopes().pop().expect("queued envelope");
        worker
            .reject_unsent_intent(
                &env.client_order_id,
                "PostOnly order would immediately match",
            )
            .await;
        engine.tick().unwrap();
    }
    assert_eq!(
        engine
            .telemetry()
            .counters
            .snapshot()
            .expected_reject_cooldowns,
        1
    );
    assert_eq!(engine.telemetry().counters.snapshot().fatal_reject_halts, 0);
    assert_eq!(
        engine.trading_mode(),
        TradingMode::Normal,
        "Expected reject cooldown must NEVER globally pause Engine"
    );

    // Same (venue, symbol, side) is blocked during 60s cooldown...
    let blocked_ts = t0 + 20_000;
    clock.set(blocked_ts);
    assert!(
        engine
            .submit_order_intent_envelope(
                make_envelope(
                    "BTCUSDT",
                    Side::Buy,
                    VenueId::BYBIT_LINEAR,
                    TimeInForce::PostOnly,
                    blocked_ts,
                ),
                blocked_ts,
                None,
            )
            .is_err(),
        "cooled-down (BYBIT_LINEAR, BTCUSDT, Buy) must be blocked by risk review"
    );
    assert!(worker.receive_envelopes().is_empty());

    // ...while opposite side (Sell) and another symbol (ETHUSDT Buy) STILL pass!
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "BTCUSDT",
                Side::Sell,
                VenueId::BYBIT_LINEAR,
                TimeInForce::PostOnly,
                blocked_ts,
            ),
            blocked_ts,
            None,
        )
        .unwrap();
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "ETHUSDT",
                Side::Buy,
                VenueId::BYBIT_LINEAR,
                TimeInForce::PostOnly,
                blocked_ts,
            ),
            blocked_ts,
            None,
        )
        .unwrap();
    let admitted = worker.receive_envelopes();
    assert_eq!(
        admitted.len(),
        2,
        "other sides/symbols must stay unaffected"
    );
    for env in admitted {
        // Release reservations cleanly with Transient rejects (must NOT trigger Fatal halt).
        worker
            .reject_unsent_intent(&env.client_order_id, "temporary network timeout")
            .await;
    }
    engine.tick().unwrap();
    assert_eq!(engine.telemetry().counters.snapshot().fatal_reject_halts, 0);
    assert_eq!(engine.trading_mode(), TradingMode::Normal);

    // Advance clock past 60s -> BTCUSDT Buy is allowed again!
    let after_cooldown = t0 + 100_000_000;
    clock.set(after_cooldown);

    // Now 3 consecutive Fatal rejects trigger protective cancel-all + TradingMode::Paused!
    for i in 0..3_u64 {
        let ts = after_cooldown + i * 1_000;
        clock.set(ts);
        engine
            .submit_order_intent_envelope(
                make_envelope(
                    "BTCUSDT",
                    Side::Buy,
                    VenueId::BYBIT_LINEAR,
                    TimeInForce::PostOnly,
                    ts,
                ),
                ts,
                None,
            )
            .unwrap();
        let env = worker.receive_envelopes().pop().expect("queued envelope");
        worker
            .reject_unsent_intent(&env.client_order_id, "insufficient margin balance")
            .await;
        engine.tick().unwrap();
    }
    assert_eq!(engine.telemetry().counters.snapshot().fatal_reject_halts, 1);
    assert_eq!(
        engine.trading_mode(),
        TradingMode::Paused,
        "3 consecutive Fatal rejects must switch Engine to TradingMode::Paused"
    );

    // Verify protective cancel-all command was dispatched for the resting SOLUSDT order!
    let cmd = ctrl_rx
        .try_recv()
        .expect("fatal reject halt must dispatch protective cancel-all");
    match cmd {
        ControlCommand::CancelOrders { targets, scope, .. } => {
            assert!(matches!(scope, CancelScope::All));
            assert!(
                targets.iter().any(|t| t.order_id == resting_oid),
                "resting SOLUSDT order must be included in protective cancel-all"
            );
        }
        other => panic!("expected protective CancelOrders command, got {:?}", other),
    }
}

#[test]
fn venue_execution_capabilities_single_source_of_truth_covers_core_venues() {
    let bybit = VenueExecutionCapabilities::for_venue(VenueId::BYBIT_LINEAR);
    assert!(bybit.can_cancel_by_client_id);
    assert!(bybit.supports_native_modify);
    assert!(bybit.supports_cancel_all);
    assert!(bybit.supports_tif(TimeInForce::PostOnly));
    assert_eq!(bybit.client_order_id_max_len, 36);

    let binance_spot = VenueExecutionCapabilities::for_venue(VenueId::BINANCE);
    assert!(binance_spot.can_cancel_by_client_id);
    assert!(!binance_spot.supports_native_modify);
    assert_eq!(binance_spot.client_order_id_max_len, 36);

    let binance_fut = VenueExecutionCapabilities::for_venue(VenueId::BINANCE_FUTURES);
    assert!(binance_fut.can_cancel_by_client_id);
    assert!(!binance_fut.supports_native_modify);
    assert!(binance_fut.supports_batch_orders);
    assert!(binance_fut.supports_tif(TimeInForce::PostOnly));
    assert_eq!(binance_fut.client_order_id_max_len, 36);

    let poly = VenueExecutionCapabilities::for_venue(VenueId::POLYMARKET);
    assert!(!poly.can_cancel_by_client_id);
    assert!(!poly.supports_native_modify);
    assert!(poly.supports_batch_orders);
    assert!(poly.supports_cancel_all);
    assert_eq!(
        ports::classify_cancel_reject_reason("Binance -2011 Unknown order sent"),
        CancelRejectKind::AlreadyFilledOrUnknown
    );
    assert_eq!(
        ports::classify_cancel_reject_reason("Bybit 110001 order does not exist"),
        CancelRejectKind::AlreadyFilledOrUnknown
    );
}

#[tokio::test]
async fn simulated_trade_through_post_only_rejects_after_order_new_trigger_expected_cooldown() {
    let t0 = now_micros();
    let clock = TestClock::new(t0);
    let (mut engine, mut worker_queues) =
        build_risk_engine_with_clock(clock.clone(), VenueId::BYBIT_LINEAR);
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::BYBIT_LINEAR,
        ExecutionPriceProtection::CanonicalBook,
    )]));
    engine.set_final_cancellation_venues(std::collections::HashSet::from([VenueId::BYBIT_LINEAR]));

    let ingester = engine.create_event_ingester_pair();
    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Snapshot(ports::MarketSnapshot {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: t0,
            bids: vec![ports::BookLevel {
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::from(10)),
            }],
            asks: vec![ports::BookLevel {
                price: Price(Decimal::from(101)),
                quantity: Quantity(Decimal::from(10)),
            }],
            sequence: 1,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(t0)),
                exchange_trade: None,
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(t0)),
                exchange_publish: None,
            },
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();

    let market_reader = engine.market_reader();
    worker_queues.set_market_reader(market_reader.clone());

    let sim = runtime::SimulatedExecutionClient::with_trade_through_paper(
        VenueId::BYBIT_LINEAR,
        runtime::TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            post_only_reject_on_cross: true,
            ..runtime::TradeThroughPaperConfig::default()
        },
    );
    assert!(sim.bind_market_reader(market_reader.clone()));
    let sim_telemetry = sim.telemetry();

    let (worker_task, ctrl_tx) = ExecutionWorkerBuilder::new(
        ExecutionWorkerConfig::default(),
        worker_queues,
        vec![Box::new(sim)],
    )
    .with_venue_to_client(HashMap::from([(VenueId::BYBIT_LINEAR, 0)]))
    .with_account_to_client(HashMap::from([(AccountId("acct-1".into()), 0)]))
    .spawn();
    engine.set_execution_control_sender(ctrl_tx.clone());

    let crossing_envelope = |ts: Timestamp| {
        let mut intent = OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(101))), // crosses ask=101 -> PostOnly reject!
                time_in_force: TimeInForce::PostOnly,
                strategy_id: "p0-3-sim-tt-e2e".into(),
            },
            Some(VenueId::BYBIT_LINEAR),
        );
        intent.product_type = hft_core::ProductType::Perp;
        let mut lifecycle = OrderIntentLifecycle::new(ts, ts.saturating_add(60_000_000));
        lifecycle.max_slippage_bps = Some(500);
        lifecycle.max_order_notional = Some(Decimal::from(100_000));
        lifecycle.max_order_quantity = Some(Decimal::from(100));
        let mut env =
            OrderIntentEnvelope::new(intent, lifecycle).with_account_id(AccountId("acct-1".into()));
        env.price_reference = market_reader.load().execution_price_reference(&env.intent);
        env
    };

    // Submit 5 consecutive crossing PostOnly Buy orders; each emits local OrderNew followed by
    // async SimulatedExecutionClient OrderReject("PostOnly order would cross BBO...").
    for i in 0..5_u64 {
        let ts = now_micros();
        clock.set(ts);
        engine
            .submit_order_intent_envelope(crossing_envelope(ts), ts, None)
            .expect("crossing PostOnly Buy #1..#5 admitted before cooldown");
        let target_rejects = i + 1;
        for _ in 0..100 {
            engine.tick().unwrap();
            if engine.get_statistics().orders_rejected >= target_rejects {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            engine.get_statistics().orders_rejected >= target_rejects,
            "expected simulated PostOnly reject #{target_rejects} to reach Engine"
        );
    }

    assert!(
        sim_telemetry.snapshot().post_only_reject_count >= 5,
        "SimulatedExecutionClient must record >= 5 PostOnly rejects"
    );
    assert!(
        engine
            .telemetry()
            .counters
            .snapshot()
            .expected_reject_cooldowns
            >= 1,
        "5 consecutive OrderNew->OrderReject PostOnly pairs MUST trigger expected_reject_cooldowns"
    );
    assert_eq!(
        engine.trading_mode(),
        TradingMode::Normal,
        "Expected cooldown must NEVER globally pause Engine"
    );

    // Subsequent non-reduce-only Buy on (BYBIT_LINEAR, BTCUSDT, Buy) MUST be blocked during cooldown!
    let blocked_ts = now_micros();
    clock.set(blocked_ts);
    assert!(
        engine
            .submit_order_intent_envelope(crossing_envelope(blocked_ts), blocked_ts, None)
            .is_err(),
        "non-reduce-only Buy on cooled-down (BYBIT_LINEAR, BTCUSDT, Buy) must be blocked"
    );

    drop(ctrl_tx);
    worker_task.abort();
    let _ = worker_task.await;
}

#[tokio::test]
async fn async_ws_fatal_rejects_after_order_new_trigger_fatal_halt_and_sync_cancel_all() {
    let t0 = 7_000_000_000_u64;
    let clock = TestClock::new(t0);
    let (mut engine, mut worker) =
        build_risk_engine_with_clock(clock.clone(), VenueId::BINANCE_FUTURES);
    engine
        .set_final_cancellation_venues(std::collections::HashSet::from([VenueId::BINANCE_FUTURES]));
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);

    // Seed a resting confirmed open order on SOLUSDT to verify protective cancel-all fires.
    engine
        .submit_order_intent_envelope(
            make_envelope(
                "SOLUSDT",
                Side::Buy,
                VenueId::BINANCE_FUTURES,
                TimeInForce::GTC,
                t0,
            ),
            t0,
            None,
        )
        .unwrap();
    let resting_env = worker.receive_envelopes().pop().unwrap();
    let resting_oid = OrderId("sol-resting-fatal-1".into());
    worker
        .send_event(ExecutionEvent::OrderNew {
            order_id: resting_oid.clone(),
            client_order_id: Some(resting_env.client_order_id),
            account_id: resting_env.account_id,
            symbol: resting_env.intent.symbol,
            side: resting_env.intent.side,
            quantity: resting_env.intent.quantity,
            requested_price: resting_env.intent.price,
            arrival_price: resting_env.intent.price,
            timestamp: t0,
            venue: resting_env.intent.target_venue,
            strategy_id: resting_env.intent.strategy_id,
        })
        .unwrap();
    worker
        .send_event(ExecutionEvent::OrderAck {
            order_id: resting_oid.clone(),
            timestamp: t0 + 100,
        })
        .unwrap();
    engine.tick().unwrap();

    // Emit 3 consecutive async WS Fatal flows: OrderNew followed by OrderReject("MARGIN_NOT_SUFFICIENT (-2019)").
    // OrderNew MUST NOT reset the Fatal streak!
    for i in 0..3_u64 {
        let ts = t0 + 10_000 + i * 1_000;
        clock.set(ts);
        engine
            .submit_order_intent_envelope(
                make_envelope(
                    "BTCUSDT",
                    Side::Buy,
                    VenueId::BINANCE_FUTURES,
                    TimeInForce::GTC,
                    ts,
                ),
                ts,
                None,
            )
            .unwrap();
        let env = worker.receive_envelopes().pop().expect("queued envelope");
        let oid = OrderId(format!("ws-fatal-{i}"));
        worker
            .send_event(ExecutionEvent::OrderNew {
                order_id: oid.clone(),
                client_order_id: Some(env.client_order_id),
                account_id: env.account_id,
                symbol: env.intent.symbol,
                side: env.intent.side,
                quantity: env.intent.quantity,
                requested_price: env.intent.price,
                arrival_price: env.intent.price,
                timestamp: ts,
                venue: env.intent.target_venue,
                strategy_id: env.intent.strategy_id,
            })
            .unwrap();
        engine.tick().unwrap();
        worker
            .send_event(ExecutionEvent::OrderReject {
                order_id: oid,
                reason: "MARGIN_NOT_SUFFICIENT (-2019)".into(),
                timestamp: ts + 50,
            })
            .unwrap();
        engine.tick().unwrap();
    }

    assert_eq!(
        engine.telemetry().counters.snapshot().fatal_reject_halts,
        1,
        "3 consecutive async WS OrderNew->OrderReject(MARGIN_NOT_SUFFICIENT) MUST trigger fatal halt"
    );
    assert_eq!(
        engine.trading_mode(),
        TradingMode::Paused,
        "Fatal halt MUST transition Engine to TradingMode::Paused"
    );
    let cmd = ctrl_rx
        .try_recv()
        .expect("Fatal halt MUST dispatch synchronous protective cancel-all");
    match cmd {
        ControlCommand::CancelOrders { targets, scope, .. } => {
            assert!(matches!(scope, CancelScope::All));
            assert!(
                targets.iter().any(|t| t.order_id == resting_oid),
                "resting SOLUSDT order must be canceled on Fatal halt"
            );
        }
        other => panic!("expected CancelOrders on Fatal halt, got {other:?}"),
    }
}
