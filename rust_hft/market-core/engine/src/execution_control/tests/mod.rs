#![allow(unused_imports)]
use super::reconcile_balances::*;
use super::reconcile_holdings::*;
use super::*;
use crate::execution_worker::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand};
use crate::{EngineConfig, TradingMode};
use hft_core::{
    AccountCapability, AccountId, HftError, HftResult, OrderId, Price, ProductType, Quantity, Side,
    Symbol, VenueId,
};
use oms_core::OmsCore;
use ports::{
    AccountBalance, AccountExecutionAdmission, AccountExecutionEnvironment,
    AccountExternalReadback, AccountReadbackState, AssetInventoryCapability, AssetInventoryRecord,
    ExecutionEvent, OrderManager, OrderRecord, OrderStatus, OrderUpdate, PortfolioManager,
    RegisterOrderParams,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

mod bootstrap;
mod commands;
mod reconcile;

pub(super) struct ReconcileOrderManager {
    pub(super) order: OrderRecord,
}

pub(super) struct TestPortfolio {
    pub(super) state: ports::PortfolioState,
    pub(super) snapshot: snapshot::SnapshotContainer<ports::AccountView>,
}

impl Default for TestPortfolio {
    fn default() -> Self {
        let account_view = ports::AccountView::default();
        Self {
            state: ports::PortfolioState {
                account_view: account_view.clone(),
                total_fees: Decimal::ZERO,
                order_meta: HashMap::new(),
                market_prices: HashMap::new(),
                processed_fill_ids: HashMap::new(),
                processed_fee_ids: HashMap::new(),
                recent_accounting_event_ids: Vec::new(),
                reconciliation_exceptions: Vec::new(),
                canonical_state_digest: None,
            },
            snapshot: snapshot::SnapshotContainer::new(account_view),
        }
    }
}

impl PortfolioManager for TestPortfolio {
    fn register_order(&mut self, order_id: OrderId, symbol: Symbol, side: Side) -> bool {
        self.state.order_meta.insert(order_id, (symbol, side));
        true
    }

    fn on_execution_event(&mut self, _event: &ExecutionEvent) {}

    fn reader(&self) -> Arc<dyn snapshot::SnapshotReader<ports::AccountView>> {
        self.snapshot.reader()
    }

    fn update_market_prices(&mut self, prices: &HashMap<Symbol, Price>) {
        self.state.market_prices.extend(prices.clone());
    }

    fn update_cash_balance(&mut self, cash_balance: Decimal) -> Result<(), String> {
        self.state.account_view.cash_balance = cash_balance;
        self.snapshot
            .store(Arc::new(self.state.account_view.clone()));
        Ok(())
    }

    fn publish_account_readback(&mut self, account_view: ports::AccountView) -> Result<(), String> {
        self.state.account_view = account_view.clone();
        self.snapshot.store(Arc::new(account_view));
        Ok(())
    }

    fn export_state(&self) -> ports::PortfolioState {
        self.state.clone()
    }

    fn import_state(&mut self, state: ports::PortfolioState) {
        self.snapshot.store(Arc::new(state.account_view.clone()));
        self.state = state;
    }
}

impl OrderManager for ReconcileOrderManager {
    fn order_risk_view(&self, order_id: &OrderId) -> Option<ports::OrderRiskView<'_>> {
        (self.order.order_id == *order_id).then(|| (&self.order).into())
    }
    fn register_order(&mut self, _params: RegisterOrderParams) -> bool {
        true
    }

    fn on_execution_event(&mut self, _event: &ExecutionEvent) -> Option<OrderUpdate> {
        None
    }

    fn export_state(&self) -> HashMap<OrderId, OrderRecord> {
        HashMap::from([(self.order.order_id.clone(), self.order.clone())])
    }

    fn import_state(&mut self, _state: HashMap<OrderId, OrderRecord>) {}

    fn open_order_pairs_by_strategy(&self, _strategy_id: &str) -> Vec<(OrderId, Symbol)> {
        Vec::new()
    }

    fn reconcile_with_exchange(
        &self,
        exchange_orders: &[ports::OpenOrder],
    ) -> OrderReconciliationReport {
        if exchange_orders.is_empty() {
            OrderReconciliationReport {
                local_only: vec![ports::LocalOnlyOrder {
                    order_id: self.order.order_id.clone(),
                    symbol: self.order.symbol.clone(),
                    status: self.order.status,
                }],
                ..Default::default()
            }
        } else {
            OrderReconciliationReport::default()
        }
    }
}

pub(super) fn engine_with_equity(equity: Decimal) -> Arc<Mutex<Engine>> {
    let engine = Engine::new(EngineConfig::default());
    let account = ports::AccountView {
        cash_balance: equity,
        ..Default::default()
    };
    engine.account_snapshots.store(Arc::new(account));
    Arc::new(Mutex::new(engine))
}

pub(super) fn balance(asset: &str, total: Decimal, usd_value: Option<Decimal>) -> AccountBalance {
    AccountBalance {
        asset: asset.to_string(),
        available: total,
        frozen: Decimal::ZERO,
        total,
        usd_value,
    }
}

pub(super) fn asset(asset: &str, available: i64, locked: i64) -> AssetInventoryRecord {
    AssetInventoryRecord {
        asset: asset.to_string(),
        available: Decimal::from(available),
        locked: Decimal::from(locked),
        total: Decimal::from(available + locked),
        usd_value: Some(Decimal::from(available + locked)),
    }
}

pub(super) fn spot_inventory_snapshot(
    inventory: Vec<AssetInventoryRecord>,
    venue: Option<VenueId>,
    account_id: Option<&str>,
) -> WorkerReconcileSnapshot {
    WorkerReconcileSnapshot {
        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
            client_index: 0,
            venue,
            account_id: account_id.map(|value| AccountId(value.to_string())),
            account_environment: None,
            account_admission: None,
            open_orders: Ok(Vec::new()),
            cancellable_orders: Ok(Vec::new()),
            balances: Some(Ok(Vec::new())),
            positions: None,
            recent_fills: Some(Ok(Vec::new())),
            asset_inventory_capability: Some(
                AssetInventoryCapability::AuthoritativeAssetInventory {
                    product_type: hft_core::ProductType::Spot,
                },
            ),
            asset_inventory: Some(Ok(inventory)),
        }],
    }
}

pub(super) async fn reconcile_with_balances(
    engine: Arc<Mutex<Engine>>,
    balances: Result<Vec<AccountBalance>, HftError>,
) -> RuntimeReconciliationReport {
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true)
        .with_balance_tolerance_usd(Decimal::ONE);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("control command") {
            ControlCommand::Reconcile {
                include_balances,
                include_positions,
                include_recent_fills,
                reply,
            } => {
                assert!(include_balances);
                assert!(include_positions);
                assert!(include_recent_fills);
                reply
                    .send(WorkerReconcileSnapshot {
                        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                            client_index: 0,
                            venue: Some(VenueId::MOCK),
                            account_id: None,
                            open_orders: Ok(Vec::new()),
                            balances: Some(balances),
                            positions: Some(Ok(Vec::new())),
                            recent_fills: Some(Ok(Vec::new())),
                            asset_inventory_capability: Some(
                                AssetInventoryCapability::PositionSnapshotRequired,
                            ),
                            ..Default::default()
                        }],
                    })
                    .expect("send reconciliation");
            }
            _ => panic!("unexpected control command"),
        }
    });
    let report = control.reconcile(true).await.expect("reconcile");
    worker.await.expect("worker task");
    report
}

pub(super) fn polymarket_account_snapshot(
    open_orders: Vec<ports::OpenOrder>,
) -> WorkerReconcileSnapshot {
    let token = Symbol::new("112548421964662546558474258688565408276");
    WorkerReconcileSnapshot {
        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
            client_index: 0,
            venue: Some(VenueId::POLYMARKET),
            account_id: Some(hft_core::AccountId("polymarket-main".to_string())),
            asset_inventory_capability: Some(
                ports::AssetInventoryCapability::PositionSnapshotRequired,
            ),
            open_orders: Ok(open_orders),
            balances: Some(Ok(vec![balance(
                "pUSD",
                Decimal::from(80),
                Some(Decimal::from(80)),
            )])),
            positions: Some(Ok(vec![ports::Position {
                symbol: token.clone(),
                quantity: Quantity(Decimal::from(2)),
                avg_price: Price(Decimal::new(45, 2)),
                unrealized_pnl: Decimal::new(10, 2),
                realized_pnl: Decimal::ZERO,
            }])),
            recent_fills: Some(Ok(vec![ports::AccountFill {
                fill_id: "historical-fill-1".to_string(),
                order_id: OrderId("historical-order-1".to_string()),
                symbol: token,
                side: Side::Buy,
                price: Price(Decimal::new(45, 2)),
                quantity: Quantity(Decimal::from(2)),
                fee: None,
                timestamp: 1,
            }])),
            ..Default::default()
        }],
    }
}

// These tests inspect replacement shape guards after the independent restore barrier.
pub(super) fn admit_replacement_fixture(engine: &mut Engine) {
    let mut orders = engine.export_oms_state();
    assert_eq!(orders.len(), 1);
    let mut order = orders.drain().next().unwrap().1;
    order.client_order_id = Some(format!("admitted-{}", order.order_id.0));
    order.strategy_id = Some("replacement-fixture".into());
    order.limit_price = order
        .limit_price
        .or(order.avg_price)
        .or(Some(Price(Decimal::ONE)));
    let mut envelope = ports::OrderIntentEnvelope::new(
        ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: order.symbol.clone(),
                side: order.side,
                quantity: order.qty,
                order_type: hft_core::OrderType::Limit,
                price: order.limit_price,
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "replacement-fixture".into(),
            },
            order.venue,
        ),
        ports::OrderIntentLifecycle::new(hft_core::now_micros(), u64::MAX),
    );
    envelope.client_order_id = order.client_order_id.clone().unwrap();
    engine
        .risk_reservations
        .reserve(crate::risk_reservations::Valuation::from_envelope(&envelope).unwrap())
        .unwrap();
    engine.set_order_manager(Box::new(ReconcileOrderManager {
        order: order.clone(),
    }));
    engine.risk_reservations.observe(
        &ExecutionEvent::OrderNew {
            order_id: order.order_id.clone(),
            client_order_id: order.client_order_id.clone(),
            account_id: order.account_id.clone(),
            symbol: order.symbol.clone(),
            side: order.side,
            quantity: order.qty,
            requested_price: order.limit_price,
            arrival_price: None,
            timestamp: hft_core::now_micros(),
            venue: order.venue,
            strategy_id: "replacement-fixture".into(),
        },
        Some((&order).into()),
        &std::collections::HashSet::new(),
        false,
    );
    engine
        .import_risk_reservations(engine.export_risk_reservations())
        .unwrap();
    engine
        .confirm_risk_readback(&WorkerReconcileSnapshot {
            clients: Vec::new(),
        })
        .unwrap();
    engine.resume_trading();
    assert_eq!(engine.trading_mode(), TradingMode::Normal);
}
