#![allow(unused_imports)]
use super::venue_validation::*;
use super::*;
use async_trait::async_trait;
use engine::{create_execution_queues, rate_budget::RateBudget, ExecutionQueueConfig};
use futures::stream;
use hft_core::*;
use ports::*;
use rust_decimal::Decimal;
use shared_instrument::InstrumentId;
use std::collections::HashMap;
use std::sync::Arc;

mod builder;
mod lifecycle;
mod venue_validation;

pub(super) struct RateBudgetTestClient {
    pub(super) attempts: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) product: ProductType,
}

#[async_trait]
impl ExecutionClient for RateBudgetTestClient {
    async fn place_order(&mut self, _intent: ports::OrderIntent) -> HftResult<OrderId> {
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(HftError::SubmissionNotAttempted(
            "rate-budget test adapter".into(),
        ))
    }

    async fn cancel_order(&mut self, _order_id: &OrderId) -> HftResult<()> {
        Ok(())
    }

    async fn modify_order(
        &mut self,
        _order_id: &OrderId,
        _new_quantity: Option<Quantity>,
        _new_price: Option<Price>,
    ) -> HftResult<OrderId> {
        Err(HftError::SubmissionNotAttempted(
            "rate-budget test adapter".into(),
        ))
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        Ok(Box::pin(stream::pending()))
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        Ok(Vec::new())
    }

    fn asset_inventory_capability(&self) -> AssetInventoryCapability {
        if self.product == ProductType::Spot {
            AssetInventoryCapability::Unsupported
        } else {
            AssetInventoryCapability::PositionSnapshotRequired
        }
    }

    async fn connect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: true,
            latency_ms: Some(0.0),
            last_heartbeat: now_micros(),
        }
    }
}

pub(super) struct UnsentRejectionProbe {
    pub(super) inner: Box<dyn ports::RiskManager>,
    pub(super) notices: tokio::sync::mpsc::Sender<String>,
}

impl ports::RiskManager for UnsentRejectionProbe {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<ports::OrderIntentEnvelope>,
        context: ports::RiskReviewContext<'_>,
        specs: &HashMap<VenueId, ports::VenueSpec>,
    ) -> Vec<ports::OrderIntentEnvelope> {
        self.inner
            .review_envelopes_with_venue_specs(envelopes, context, specs)
    }
    fn on_execution_event(&mut self, event: &ExecutionEvent) {
        self.inner.on_execution_event(event);
    }
    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
        self.notices
            .try_send(reason.to_owned())
            .expect("two expected rejections fit the bounded probe");
        self.inner.on_unsent_intent_rejection(reason, timestamp);
    }
    fn emergency_stop(&mut self) -> HftResult<()> {
        self.inner.emergency_stop()
    }
    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        self.inner.get_risk_metrics()
    }
    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.inner.should_halt_trading(account)
    }
    fn risk_metrics(&self) -> ports::RiskMetrics {
        self.inner.risk_metrics()
    }
}

pub(super) async fn check_system_builder_rate_budget(
    product: ProductType,
    routed: bool,
    quotas: Option<(u32, u32)>,
    bind_egress: bool,
) {
    use engine::rate_budget::{
        RateBudgetKey, RateBudgetOperation, RateBudgetScope, RateBudgetSpec,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let venue = if product == ProductType::Spot {
        VenueId::BINANCE
    } else {
        VenueId::BINANCE_FUTURES
    };
    let account = AccountId("rate-budget-account".into());
    let egress = "runtime-egress";
    let mut config = SystemConfig::default();
    let mut venue_config = live_venue_config();
    config.risk.global_position_limit = Decimal::from(10);
    config.risk.global_notional_limit = Decimal::from(1_000);
    config.risk.max_orders_per_second = 100;
    venue_config.account_id = Some(account.0.clone());
    venue_config.execution_mode = Some("Testnet".into());
    if product != ProductType::Spot {
        venue_config.inst_type = Some("usdm".into());
        venue_config.execution_config = Some(serde_yaml::from_str("market: usdm").unwrap());
    }
    config.venues.push(venue_config);
    config.engine.ack_timeout_ms = 0;
    config.engine.reconcile_interval_ms = 0;
    config.engine.intent_max_latency_us = 1_000_000;
    // This rate-limit wiring test tolerates scheduler jitter in the quote age.
    config.engine.stale_us = 1_000_000;
    config.engine.intent_max_slippage_bps = Some(25);
    config.engine.intent_max_order_notional = Some(Decimal::from(1000));
    config.engine.intent_max_order_quantity = Some(Decimal::from(10));
    config
        .strategy_accounts
        .insert("rate-budget".into(), account.0.clone());
    if routed {
        config.router = Some(ports::RouterConfig::SameVenue {
            default_venue: "binance".into(),
        });
    }
    let admission = AccountExecutionAdmission {
        account_id: account.clone(),
        venue,
        product_type: product,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref:rate-budget-test".into(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances: vec![AccountBalance {
                asset: "USDT".into(),
                available: Decimal::from(1000),
                frozen: Decimal::ZERO,
                total: Decimal::from(1000),
                usd_value: Some(Decimal::from(1000)),
            }],
            capability: AccountCapability {
                can_trade_crypto_spot: true,
                ..Default::default()
            },
            regional_compliance_attestation_id: "rate-budget-compliance-test".into(),
            receipt_id: "rate-budget-account-test".into(),
            evidence_digest: "sha256:test".into(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: Decimal::from(1000),
        max_open_orders: 10,
        kill_switch_active: false,
        ready: true,
    };
    let mut budget = match quotas {
        Some((account_quota, egress_quota)) => RateBudget::new(
            [
                (RateBudgetScope::Account(account.clone()), account_quota),
                (RateBudgetScope::Egress(egress.into()), egress_quota),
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
            }),
        )
        .unwrap(),
        None => RateBudget::default(),
    };
    if quotas.is_some() {
        budget
            .admit(
                venue,
                product,
                RateBudgetOperation::NewOrder,
                &account,
                egress,
            )
            .unwrap();
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut builder = SystemBuilder::new(config)
        .with_execution_account_admissions(HashMap::from([(account.clone(), admission)]))
        .register_execution_client_with_key_and_kind(
            RateBudgetTestClient {
                attempts: attempts.clone(),
                product,
            },
            venue,
            Some(account.clone()),
            product != ProductType::Spot,
        );
    if quotas.is_some() || bind_egress {
        builder = builder.with_execution_rate_budget(
            budget,
            if bind_egress {
                HashMap::from([(account.clone(), egress.into())])
            } else {
                HashMap::new()
            },
        );
    }
    let mut runtime = builder.build();
    let (notices, mut rejections) = tokio::sync::mpsc::channel(2);
    runtime
        .engine
        .lock()
        .await
        .register_risk_manager_boxed(Box::new(UnsentRejectionProbe {
            inner: crate::RiskManagerFactory::create_strategy_aware_risk_manager(
                &runtime.config.risk,
            ),
            notices,
        }));
    runtime.start().await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), async {
        let (reply, response) = tokio::sync::oneshot::channel();
        runtime
            .exec_control_tx
            .as_ref()
            .unwrap()
            .send(engine::execution_worker::ControlCommand::Reconcile {
                include_balances: false,
                include_positions: false,
                include_recent_fills: false,
                reply,
            })
            .unwrap();
        response.await.unwrap();
        let mut engine = runtime.engine.lock().await;
        engine.add_venue_spec(
            venue,
            ports::VenueSpec {
                name: "rate-budget-fixture".into(),
                ..ports::VenueSpec::default()
            },
        );
        // Pass the CEX price and size gates before testing rate admission.
        let now = now_micros();
        let ingester = engine.create_event_ingester_pair();
        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: now,
                bids: vec![BookLevel::new_unchecked(99.9, 10.0)],
                asks: vec![BookLevel::new_unchecked(100.0, 10.0)],
                sequence: 1,
                source_venue: Some(venue),
                timestamps: hft_core::MarketDataTimestamps::local_only(
                    hft_core::LocalReceiveTimestamp::new(now),
                ),
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        for _ in 0..2 {
            let mut intent = ports::OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(100))),
                    time_in_force: TimeInForce::IOC,
                    strategy_id: "rate-budget".into(),
                },
                Some(venue),
            );
            intent.product_type = product;
            engine.submit_order_intent(intent).unwrap();
            // This fixture reaches the worker rate budget after the independent risk cooldown.
            tokio::time::sleep(Duration::from_millis(110)).await;
        }
        drop(engine);
        let mut reasons = Vec::new();
        while reasons.len() < 2 {
            reasons.push(rejections.recv().await.unwrap());
        }
        reasons
    })
    .await;
    runtime.stop().await.unwrap();
    let reasons = outcome.expect("spawned worker must return both order rejections");
    if let Some((account_quota, _)) = quotas.filter(|_| bind_egress) {
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "first order reaches the non-simulated adapter"
        );
        let dimension = if account_quota == 2 {
            "account"
        } else {
            "egress"
        };
        assert!(
            reasons[0].contains("rate-budget test adapter"),
            "{reasons:?}"
        );
        assert_eq!(reasons[1], format!("local rate budget rejected new order: {dimension} rate budget exhausted for NewOrder"));
    } else {
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        let expected = if bind_egress {
            "local rate budget rejected new order: unconfigured account rate budget for NewOrder"
        } else {
            "local rate budget rejected new order: missing runtime-bound egress identity for rate budget"
        };
        assert!(
            reasons.iter().all(|reason| reason == expected),
            "{reasons:?}"
        );
    }
}

#[derive(Default)]
pub(super) struct AuthoritativeBalanceClient {
    pub(super) equity_usd: Decimal,
    pub(super) open_orders: Vec<OpenOrder>,
    pub(super) recent_fills: Option<Vec<ports::AccountFill>>,
    pub(super) fill_reads: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl ExecutionClient for AuthoritativeBalanceClient {
    fn supports_position_snapshot(&self) -> bool {
        true
    }

    async fn get_positions(&self) -> HftResult<Vec<ports::Position>> {
        Ok(Vec::new())
    }

    fn supports_recent_fills_snapshot(&self) -> bool {
        true
    }

    async fn list_recent_fills(&self) -> HftResult<Vec<ports::AccountFill>> {
        self.fill_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.recent_fills
            .clone()
            .ok_or_else(|| HftError::Network("recent fill readback unavailable".into()))
    }

    async fn place_order(&mut self, _intent: ports::OrderIntent) -> HftResult<hft_core::OrderId> {
        Err(HftError::Execution(
            "test client does not place orders".to_string(),
        ))
    }

    async fn cancel_order(&mut self, _order_id: &hft_core::OrderId) -> HftResult<()> {
        Err(HftError::Execution("test client has no orders".to_string()))
    }

    async fn modify_order(
        &mut self,
        _order_id: &hft_core::OrderId,
        _new_quantity: Option<hft_core::Quantity>,
        _new_price: Option<hft_core::Price>,
    ) -> HftResult<hft_core::OrderId> {
        Err(HftError::Execution("test client has no orders".to_string()))
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        Ok(Box::pin(stream::pending()))
    }

    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        Ok(self.open_orders.clone())
    }

    async fn get_balance(&self) -> HftResult<Vec<AccountBalance>> {
        Ok(vec![AccountBalance {
            asset: "USDT".to_string(),
            available: self.equity_usd,
            frozen: Decimal::ZERO,
            total: self.equity_usd,
            usd_value: Some(self.equity_usd),
        }])
    }

    async fn connect(&mut self) -> HftResult<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> HftResult<()> {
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

pub(super) fn live_venue_config() -> VenueConfig {
    VenueConfig {
        name: "binance".to_string(),
        account_id: None,
        venue_type: VenueType::Binance,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
        execution_mode: Some("Live".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: None,
        simulate_execution: false,
        symbol_catalog: Vec::new(),
        data_config: None,
        execution_config: None,
    }
}

pub(super) fn configured_strategy() -> RuntimeStrategyConfig {
    RuntimeStrategyConfig {
        name: "startup-authority-test".to_string(),
        strategy_type: StrategyType::Formula,
        symbols: vec![Symbol::new("BTCUSDT")],
        params: StrategyParams::Formula {
            ast: hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Field(
                "book_imbalance".into(),
            )),
            max_order_notional: Decimal::from(100),
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: None,
        },
        risk_limits: StrategyRiskLimits::default(),
    }
}

pub(super) struct MarketPlanTestStrategy;

impl Strategy for MarketPlanTestStrategy {
    fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        "manual-market-plan"
    }

    fn id(&self) -> &str {
        "manual-market-plan:BTCUSDT"
    }
}
