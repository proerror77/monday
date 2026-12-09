#![allow(unused_imports)]
use super::reconcile_balances::*;
use super::reconcile_holdings::*;
use super::*;
use crate::execution_worker::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand};
use crate::{AccountLedger, EngineConfig, LedgerAction, TradingMode};
use hft_core::{
    AccountCapability, AccountId, HftError, HftResult, OrderId, Price, ProductType, Quantity, Side,
    Symbol, VenueId,
};
use ports::{
    AccountBalance, AccountExecutionAdmission, AccountExecutionEnvironment,
    AccountExternalReadback, AccountReadbackState, AssetInventoryCapability, AssetInventoryRecord,
    ExecutionEvent, OrderStatus,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

mod bootstrap;
mod commands;
mod reconcile;

pub(super) fn engine_with_equity(equity: Decimal) -> Arc<Mutex<Engine>> {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(equity));
    Arc::new(Mutex::new(engine))
}

pub(super) struct SeedOrderSpec<'a> {
    pub(super) order_id: OrderId,
    pub(super) client_order_id: &'a str,
    pub(super) account_id: Option<AccountId>,
    pub(super) venue: Option<VenueId>,
    pub(super) symbol: Symbol,
    pub(super) side: Side,
    pub(super) qty: Quantity,
    pub(super) limit_price: Price,
    pub(super) strategy_id: &'a str,
}

pub(super) fn seed_admitted_open_order(engine: &mut Engine, spec: SeedOrderSpec<'_>) {
    let SeedOrderSpec {
        order_id,
        client_order_id,
        account_id,
        venue,
        symbol,
        side,
        qty,
        limit_price,
        strategy_id,
    } = spec;
    let now = hft_core::now_micros();
    let mut envelope = ports::OrderIntentEnvelope::new(
        ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: symbol.clone(),
                side,
                quantity: qty,
                order_type: hft_core::OrderType::Limit,
                price: Some(limit_price),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: strategy_id.to_string(),
            },
            venue,
        ),
        ports::OrderIntentLifecycle::new(now, u64::MAX),
    )
    .with_client_order_id(client_order_id);
    if let Some(acct) = account_id.clone() {
        envelope = envelope.with_account_id(acct);
    }
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: now,
        })
        .unwrap();
    engine
        .account_ledger
        .apply(LedgerAction::AckOrder {
            order_id,
            client_order_id: Some(client_order_id.to_string()),
            account_id,
            venue,
            symbol,
            side,
            quantity: qty,
            requested_price: Some(limit_price),
            strategy_id: strategy_id.to_string(),
            is_venue_ack: true,
            timestamp_us: now,
        })
        .unwrap();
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
