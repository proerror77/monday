#![allow(unused_imports)]
use super::super::reconcile_balances::*;
use super::super::reconcile_holdings::*;
use super::super::*;
use super::*;
use crate::execution_worker::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand};
use crate::{EngineConfig, TradingMode};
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

#[tokio::test]
async fn reconciliation_is_unhealthy_when_oms_has_a_local_only_order() {
    let mut engine = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: OrderId("local-only".to_string()),
            client_order_id: "cid-local-only",
            account_id: None,
            venue: Some(VenueId::MOCK),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            qty: Quantity::from_f64(1.0).unwrap(),
            limit_price: Price::from_f64(100.0).unwrap(),
            strategy_id: "test",
        },
    );
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("control command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::MOCK),
                        account_id: None,
                        open_orders: Ok(Vec::new()),
                        balances: None,
                        positions: None,
                        recent_fills: None,
                        ..Default::default()
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.reconcile(false).await.expect("reconcile");
    assert!(report.complete);
    assert!(!report.healthy);
    assert_eq!(report.order_report.local_only.len(), 1);
    worker.await.expect("worker task");
}

#[tokio::test]
async fn reconciliation_does_not_match_same_order_id_across_client_identity() {
    let order_id = OrderId("42".to_string());
    let binance_account = AccountId("binance-main".to_string());
    let mut engine = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: order_id.clone(),
            client_order_id: "client-42",
            account_id: Some(binance_account.clone()),
            venue: Some(VenueId::BINANCE),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            qty: Quantity(Decimal::ONE),
            limit_price: Price(Decimal::from(100)),
            strategy_id: "test",
        },
    );
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn({
        async move {
            let open_order = |exchange_order_id: &str, symbol: &str| ports::OpenOrder {
                order_id: OrderId(exchange_order_id.to_string()),
                client_order_id: Some("client-42".to_string()),
                symbol: Symbol::new(symbol),
                side: Side::Buy,
                order_type: hft_core::OrderType::Limit,
                original_quantity: Quantity(Decimal::ONE),
                remaining_quantity: Quantity(Decimal::ONE),
                filled_quantity: Quantity::zero(),
                price: Some(Price(Decimal::from(100))),
                status: OrderStatus::Accepted,
                created_at: 1,
                updated_at: 1,
            };
            match worker_rx.recv().await.expect("reconcile command") {
                ControlCommand::Reconcile { reply, .. } => reply
                    .send(WorkerReconcileSnapshot {
                        clients: vec![
                            crate::execution_worker::ClientReconcileSnapshot {
                                client_index: 0,
                                venue: Some(VenueId::BINANCE),
                                account_id: Some(binance_account),
                                open_orders: Ok(vec![open_order("42", "BTCUSDT")]),
                                balances: None,
                                positions: None,
                                recent_fills: None,
                                ..Default::default()
                            },
                            crate::execution_worker::ClientReconcileSnapshot {
                                client_index: 1,
                                venue: Some(VenueId::BITGET),
                                account_id: Some(AccountId("bitget-main".to_string())),
                                open_orders: Ok(vec![
                                    open_order("42", "ETHUSDT"),
                                    open_order("bitget-42", "ETHUSDT"),
                                ]),
                                balances: None,
                                positions: None,
                                recent_fills: None,
                                ..Default::default()
                            },
                        ],
                    })
                    .expect("send reconciliation"),
                _ => panic!("unexpected control command"),
            }
        }
    });

    let report = control.reconcile(false).await.expect("reconcile");

    assert!(report.complete);
    assert!(!report.healthy);
    assert_eq!(
        report.order_report.exchange_only,
        vec![order_id, OrderId("bitget-42".to_string())]
    );
    worker.await.expect("worker task");
}

#[tokio::test]
async fn imported_oms_state_restores_account_identity_for_reconciliation() {
    let order_id = OrderId("restored-42".to_string());
    let account_id = AccountId("binance-main".to_string());
    let mut source = Engine::new(EngineConfig::default());
    seed_admitted_open_order(
        &mut source,
        SeedOrderSpec {
            order_id: order_id.clone(),
            client_order_id: "client-restored-42",
            account_id: Some(account_id.clone()),
            venue: Some(VenueId::BINANCE),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            qty: Quantity(Decimal::ONE),
            limit_price: Price(Decimal::from(100)),
            strategy_id: "alpha",
        },
    );
    let ckpt = source.export_ledger_checkpoint();

    let mut engine = Engine::new(EngineConfig::default());
    engine.set_strategy_account_mapping(HashMap::from([(
        "alpha".to_string(),
        AccountId("wrong-strategy-account".to_string()),
    )]));
    engine.import_ledger_checkpoint(ckpt).unwrap();
    assert_eq!(
        engine.get_account_for_order(&order_id),
        Some(account_id.clone())
    );
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn({
        let order_id = order_id.clone();
        async move {
            match worker_rx.recv().await.expect("reconcile command") {
                ControlCommand::Reconcile { reply, .. } => reply
                    .send(WorkerReconcileSnapshot {
                        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                            client_index: 0,
                            venue: Some(VenueId::BINANCE),
                            account_id: Some(account_id),
                            open_orders: Ok(vec![ports::OpenOrder {
                                order_id,
                                client_order_id: Some("client-restored-42".to_string()),
                                symbol: Symbol::new("BTCUSDT"),
                                side: Side::Buy,
                                order_type: hft_core::OrderType::Limit,
                                original_quantity: Quantity(Decimal::ONE),
                                remaining_quantity: Quantity(Decimal::ONE),
                                filled_quantity: Quantity::zero(),
                                price: Some(Price(Decimal::from(100))),
                                status: OrderStatus::Accepted,
                                created_at: 1,
                                updated_at: 1,
                            }]),
                            balances: None,
                            positions: None,
                            recent_fills: None,
                            ..Default::default()
                        }],
                    })
                    .expect("send reconciliation"),
                _ => panic!("unexpected control command"),
            }
        }
    });

    let report = control.reconcile(false).await.expect("reconcile");

    assert!(report.complete);
    assert!(report.healthy);
    assert!(!report.order_report.has_discrepancies());
    worker.await.expect("worker task");
}

#[tokio::test]
async fn order_only_reconciliation_does_not_publish_authoritative_account_truth() {
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let runtime_truth = engine.lock().await.runtime_truth_reader();
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("control command") {
            ControlCommand::Reconcile {
                include_balances,
                include_positions,
                include_recent_fills,
                reply,
            } => {
                assert!(!include_balances);
                assert!(!include_positions);
                assert!(!include_recent_fills);
                reply
                    .send(WorkerReconcileSnapshot {
                        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                            client_index: 0,
                            venue: Some(VenueId::POLYMARKET),
                            account_id: None,
                            open_orders: Ok(Vec::new()),
                            balances: None,
                            positions: None,
                            recent_fills: None,
                            ..Default::default()
                        }],
                    })
                    .expect("send reconciliation");
            }
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.reconcile(false).await.expect("reconcile");
    worker.await.expect("worker task");

    assert!(report.complete);
    assert!(report.healthy);
    let truth = runtime_truth.load();
    assert!(!truth.reconciliation_complete);
    assert!(!truth.reconciliation_healthy);
    assert_eq!(truth.observed_at_us, 0);
}

#[tokio::test]
async fn guarded_reconciliation_quiesces_before_snapshot_and_resumes_only_when_healthy() {
    for previous_mode in [TradingMode::Normal, TradingMode::Degraded] {
        let mut initial = Engine::new(EngineConfig::default());
        initial.set_trading_mode(previous_mode);
        let engine = Arc::new(Mutex::new(initial));
        let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
        let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
        let worker = tokio::spawn(async move {
            match worker_rx.recv().await.expect("pause command") {
                ControlCommand::SetIntake {
                    enabled: false,
                    reply,
                } => reply.send(Ok(())).expect("ack pause barrier"),
                _ => panic!("snapshot ran before intake pause"),
            }
            match worker_rx.recv().await.expect("reconcile command") {
                ControlCommand::Reconcile { reply, .. } => reply
                    .send(WorkerReconcileSnapshot {
                        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                            client_index: 0,
                            venue: Some(VenueId::POLYMARKET),
                            account_id: None,
                            open_orders: Ok(Vec::new()),
                            balances: None,
                            positions: None,
                            recent_fills: None,
                            ..Default::default()
                        }],
                    })
                    .expect("send healthy snapshot"),
                _ => panic!("unexpected command before reconciliation"),
            }
            match worker_rx.recv().await.expect("healthy resume command") {
                ControlCommand::SetIntake {
                    enabled: true,
                    reply,
                } => reply.send(Ok(())).expect("ack healthy resume"),
                _ => panic!("healthy reconciliation did not resume intake"),
            }
        });

        let report = control
            .reconcile_guarded(false)
            .await
            .expect("healthy guarded reconciliation");

        assert!(report.healthy);
        assert_eq!(engine.lock().await.trading_mode(), previous_mode);
        worker.await.expect("worker task");
    }
}

#[tokio::test]
async fn guarded_reconciliation_keeps_intake_paused_after_exchange_discrepancy() {
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("pause command") {
            ControlCommand::SetIntake {
                enabled: false,
                reply,
            } => reply.send(Ok(())).expect("ack pause barrier"),
            _ => panic!("snapshot ran before intake pause"),
        }
        let exchange_order = ports::OpenOrder {
            order_id: OrderId("exchange-only".to_string()),
            client_order_id: None,
            symbol: Symbol::new("123"),
            side: Side::Buy,
            order_type: hft_core::OrderType::Limit,
            original_quantity: Quantity(Decimal::ONE),
            remaining_quantity: Quantity(Decimal::ONE),
            filled_quantity: Quantity::zero(),
            price: Some(Price(Decimal::new(5, 1))),
            status: OrderStatus::Accepted,
            created_at: 1,
            updated_at: 1,
        };
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::POLYMARKET),
                        account_id: None,
                        open_orders: Ok(vec![exchange_order]),
                        balances: None,
                        positions: None,
                        recent_fills: None,
                        ..Default::default()
                    }],
                })
                .expect("send unhealthy snapshot"),
            _ => panic!("unexpected command before reconciliation"),
        }
        match worker_rx.recv().await.expect("unhealthy pause command") {
            ControlCommand::SetIntake {
                enabled: false,
                reply,
            } => reply.send(Ok(())).expect("ack sticky pause"),
            _ => panic!("unhealthy reconciliation attempted to resume intake"),
        }
        assert!(worker_rx.try_recv().is_err());
    });

    let report = control
        .reconcile_guarded(false)
        .await
        .expect("unhealthy report remains inspectable");

    assert!(!report.healthy);
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Paused);
    worker.await.expect("worker task");
}

#[test]
fn spot_asset_inventory_reconciliation_accepts_complete_receipt() {
    let account_id = AccountId("bybit-main".to_string());
    let mut account = ports::AccountView {
        account_id: Some(account_id.clone()),
        ..Default::default()
    };
    account
        .asset_inventory
        .insert("USDT".to_string(), asset("USDT", 90, 10));
    let snapshot = spot_inventory_snapshot(
        vec![asset("USDT", 90, 10)],
        Some(VenueId::BYBIT),
        Some("bybit-main"),
    );
    let report = reconcile_asset_inventory(&snapshot, &account).expect("Spot inventory report");

    assert!(report.complete);
    assert!(report.healthy);
    assert!(report.amount_mismatch.is_empty());
    assert_eq!(account.equity(), Decimal::ZERO);
    assert_eq!(
        spot_inventory_account_value(&snapshot, &account),
        Some(Decimal::from(100))
    );
}

#[test]
fn spot_asset_inventory_reconciliation_detects_amount_mismatch() {
    let mut account = ports::AccountView {
        account_id: Some(AccountId("bybit-main".to_string())),
        ..Default::default()
    };
    account
        .asset_inventory
        .insert("USDT".to_string(), asset("USDT", 90, 10));
    let mut exchange = asset("USDT", 89, 11);
    exchange.usd_value = Some(Decimal::from(101));
    let report = reconcile_asset_inventory(
        &spot_inventory_snapshot(vec![exchange], Some(VenueId::BYBIT), Some("bybit-main")),
        &account,
    )
    .expect("Spot inventory report");

    assert!(report.complete);
    assert!(!report.healthy);
    assert_eq!(report.amount_mismatch.len(), 1);
    assert_eq!(
        report.amount_mismatch[0].exchange_usd_value,
        Some(Decimal::from(101))
    );
}

#[test]
fn spot_asset_inventory_reconciliation_rejects_missing_immutable_mapping() {
    let report = reconcile_asset_inventory(
        &spot_inventory_snapshot(vec![asset("USDT", 1, 0)], None, Some("bybit-main")),
        &ports::AccountView::default(),
    )
    .expect("Spot inventory report");

    assert!(!report.complete);
    assert!(!report.healthy);
    assert!(report
        .client_errors
        .iter()
        .any(|error| error.contains("immutable venue/product/account mapping")));
    assert!(report
        .client_errors
        .iter()
        .any(|error| error.contains("no immutable account identity")));
}

#[test]
fn unsupported_or_unknown_asset_inventory_is_never_complete() {
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
            client_index: 0,
            venue: Some(VenueId::BYBIT),
            account_id: Some(AccountId("bybit-main".to_string())),
            open_orders: Ok(Vec::new()),
            positions: Some(Ok(Vec::new())),
            ..Default::default()
        }],
    };
    let report = reconcile_asset_inventory(&snapshot, &ports::AccountView::default())
        .expect("unsupported capability report");

    assert!(matches!(
        WorkerReconcileSnapshot::resolved_asset_inventory_capability(&snapshot.clients[0]),
        AssetInventoryCapability::Unsupported
    ));
    assert!(!snapshot.account_holdings_complete());
    assert!(!report.complete);
    assert!(!report.healthy);
}

#[tokio::test]
async fn reconcile_publishes_admission_bound_spot_inventory_without_positions() {
    let account_id = AccountId("bybit-testnet".to_string());
    let balances = vec![AccountBalance {
        asset: "USDT".to_string(),
        available: Decimal::from(90),
        frozen: Decimal::from(10),
        total: Decimal::from(100),
        usd_value: Some(Decimal::from(100)),
    }];
    let admission = AccountExecutionAdmission {
        account_id: account_id.clone(),
        venue: VenueId::BYBIT,
        product_type: ProductType::Spot,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref://bybit-testnet".to_string(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances: balances.clone(),
            capability: AccountCapability::default(),
            regional_compliance_attestation_id: "bybit-spot-eligibility".to_string(),
            receipt_id: "receipt-1".to_string(),
            evidence_digest: "digest-1".to_string(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: Decimal::ONE,
        max_open_orders: 1,
        kill_switch_active: false,
        ready: true,
    };
    let inventory = vec![asset("USDT", 90, 10)];
    let engine_value = Engine::new(EngineConfig::default());
    let engine = Arc::new(Mutex::new(engine_value));
    let engine_readback = Arc::clone(&engine);
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true)
        .with_balance_tolerance_usd(Decimal::ONE);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BYBIT),
                        account_id: Some(account_id),
                        account_environment: Some(AccountExecutionEnvironment::Testnet),
                        account_admission: Some(admission),
                        open_orders: Ok(Vec::new()),
                        cancellable_orders: Ok(Vec::new()),
                        balances: Some(Ok(balances)),
                        positions: None,
                        recent_fills: Some(Ok(Vec::new())),
                        asset_inventory_capability: Some(
                            AssetInventoryCapability::AuthoritativeAssetInventory {
                                product_type: ProductType::Spot,
                            },
                        ),
                        asset_inventory: Some(Ok(inventory)),
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected command"),
        }
    });

    let report = control.reconcile(true).await.expect("reconcile");
    worker.await.expect("worker task");
    let account = engine_readback.lock().await.get_account_view();

    assert!(report.complete);
    assert!(report.healthy);
    assert_eq!(
        account.account_id,
        Some(AccountId("bybit-testnet".to_string()))
    );
    assert_eq!(
        account.asset_inventory.get("USDT"),
        Some(&asset("USDT", 90, 10))
    );
    assert!(account.positions.is_empty());
}

#[tokio::test]
async fn reconcile_does_not_publish_admission_inventory_when_adapter_mismatches() {
    let account_id = AccountId("bybit-testnet".to_string());
    let balances = vec![AccountBalance {
        asset: "USDT".to_string(),
        available: Decimal::from(90),
        frozen: Decimal::from(10),
        total: Decimal::from(100),
        usd_value: Some(Decimal::from(100)),
    }];
    let admission = AccountExecutionAdmission {
        account_id: account_id.clone(),
        venue: VenueId::BYBIT,
        product_type: ProductType::Spot,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref://bybit-testnet".to_string(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances: balances.clone(),
            capability: AccountCapability::default(),
            regional_compliance_attestation_id: "bybit-spot-eligibility".to_string(),
            receipt_id: "receipt-1".to_string(),
            evidence_digest: "digest-1".to_string(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: Decimal::ONE,
        max_open_orders: 1,
        kill_switch_active: false,
        ready: true,
    };
    let mut existing_account = ports::AccountView {
        account_id: Some(account_id.clone()),
        ..Default::default()
    };
    existing_account
        .asset_inventory
        .insert("USDC".to_string(), asset("USDC", 4, 0));
    let engine_value = Engine::new(EngineConfig::default());
    let engine = Arc::new(Mutex::new(engine_value));
    engine
        .lock()
        .await
        .publish_account_readback(existing_account.clone())
        .expect("publish existing account readback");
    let engine_readback = Arc::clone(&engine);
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true)
        .with_balance_tolerance_usd(Decimal::ONE);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BYBIT),
                        account_id: Some(account_id),
                        account_environment: Some(AccountExecutionEnvironment::Testnet),
                        account_admission: Some(admission),
                        open_orders: Ok(Vec::new()),
                        cancellable_orders: Ok(Vec::new()),
                        balances: Some(Ok(balances)),
                        positions: None,
                        recent_fills: Some(Ok(Vec::new())),
                        asset_inventory_capability: Some(
                            AssetInventoryCapability::AuthoritativeAssetInventory {
                                product_type: ProductType::Spot,
                            },
                        ),
                        asset_inventory: Some(Ok(vec![asset("USDT", 89, 11)])),
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected command"),
        }
    });

    let report = control.reconcile(true).await.expect("reconcile");
    worker.await.expect("worker task");
    let account = engine_readback.lock().await.get_account_view();

    assert!(!report.healthy);
    assert_eq!(account.account_id, existing_account.account_id);
    assert_eq!(account.asset_inventory, existing_account.asset_inventory);
    assert_eq!(
        report
            .asset_inventory_report
            .expect("asset inventory report")
            .amount_mismatch
            .len(),
        1
    );
}

#[test]
fn bybit_spot_admission_inventory_rejects_mixed_account_scope() {
    let account_id = AccountId("bybit-testnet".to_string());
    let balances = vec![AccountBalance {
        asset: "USDT".to_string(),
        available: Decimal::from(90),
        frozen: Decimal::from(10),
        total: Decimal::from(100),
        usd_value: Some(Decimal::from(100)),
    }];
    let admission = AccountExecutionAdmission {
        account_id: account_id.clone(),
        venue: VenueId::BYBIT,
        product_type: ProductType::Spot,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref://bybit-testnet".to_string(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances,
            capability: AccountCapability::default(),
            regional_compliance_attestation_id: "bybit-spot-eligibility".to_string(),
            receipt_id: "receipt-1".to_string(),
            evidence_digest: "digest-1".to_string(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: Decimal::ONE,
        max_open_orders: 1,
        kill_switch_active: false,
        ready: true,
    };
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 0,
                venue: Some(VenueId::BYBIT),
                account_id: Some(account_id.clone()),
                account_environment: Some(AccountExecutionEnvironment::Testnet),
                account_admission: Some(admission),
                asset_inventory_capability: Some(
                    AssetInventoryCapability::AuthoritativeAssetInventory {
                        product_type: ProductType::Spot,
                    },
                ),
                ..Default::default()
            },
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 1,
                venue: Some(VenueId::BINANCE),
                account_id: Some(AccountId("other-account".to_string())),
                ..Default::default()
            },
        ],
    };
    let mut account = ports::AccountView {
        account_id: Some(account_id),
        ..Default::default()
    };
    account
        .asset_inventory
        .insert("USDC".to_string(), asset("USDC", 4, 0));
    let original_inventory = account.asset_inventory.clone();

    let error = apply_bybit_spot_admission_backed_inventory(&snapshot, &mut account, 1)
        .expect_err("mixed account scope must fail closed");

    assert!(error.contains("single canonical account scope"));
    assert_eq!(account.asset_inventory, original_inventory);
}

#[tokio::test]
async fn reconcile_rejects_spot_inventory_with_mismatched_admission_identity() {
    let client_account_id = AccountId("bybit-testnet".to_string());
    let balances = vec![AccountBalance {
        asset: "USDT".to_string(),
        available: Decimal::from(90),
        frozen: Decimal::from(10),
        total: Decimal::from(100),
        usd_value: Some(Decimal::from(100)),
    }];
    let admission = AccountExecutionAdmission {
        account_id: AccountId("other-account".to_string()),
        venue: VenueId::BYBIT,
        product_type: ProductType::Spot,
        environment: AccountExecutionEnvironment::Testnet,
        credential_reference: "secret-ref://bybit-testnet".to_string(),
        readback: AccountExternalReadback {
            state: AccountReadbackState::Enabled,
            balances: balances.clone(),
            capability: AccountCapability::default(),
            regional_compliance_attestation_id: "bybit-spot-eligibility".to_string(),
            receipt_id: "receipt-1".to_string(),
            evidence_digest: "digest-1".to_string(),
            validated_at: 1,
            valid_until: u64::MAX,
        },
        max_order_notional: Decimal::ONE,
        max_open_orders: 1,
        kill_switch_active: false,
        ready: true,
    };
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let engine_readback = Arc::clone(&engine);
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true)
        .with_balance_tolerance_usd(Decimal::ONE);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BYBIT),
                        account_id: Some(client_account_id),
                        account_environment: Some(AccountExecutionEnvironment::Testnet),
                        account_admission: Some(admission),
                        open_orders: Ok(Vec::new()),
                        cancellable_orders: Ok(Vec::new()),
                        balances: Some(Ok(balances)),
                        positions: None,
                        recent_fills: Some(Ok(Vec::new())),
                        asset_inventory_capability: Some(
                            AssetInventoryCapability::AuthoritativeAssetInventory {
                                product_type: ProductType::Spot,
                            },
                        ),
                        asset_inventory: Some(Ok(vec![asset("USDT", 90, 10)])),
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected command"),
        }
    });

    let report = control.reconcile(true).await.expect("reconcile");
    worker.await.expect("worker task");
    let account = engine_readback.lock().await.get_account_view();

    assert!(!report.complete);
    assert!(!report.healthy);
    assert!(account.account_id.is_none());
    assert!(account.asset_inventory.is_empty());
    assert!(report
        .asset_inventory_report
        .expect("asset inventory report")
        .client_errors
        .iter()
        .any(|error| error.contains("admission identity")));
}

#[tokio::test]
async fn balance_reconciliation_accepts_authoritative_equity_within_tolerance() {
    let report = reconcile_with_balances(
        engine_with_equity(Decimal::from(100)),
        Ok(vec![balance(
            "USDT",
            Decimal::from(100),
            Some(Decimal::from(100)),
        )]),
    )
    .await;

    assert!(report.complete);
    assert!(report.healthy);
    let balances = report.balance_report.expect("balance report");
    assert!(balances.complete);
    assert!(balances.healthy);
    assert_eq!(balances.difference_usd, Some(Decimal::ZERO));
}

#[tokio::test]
async fn balance_reconciliation_rejects_equity_mismatch() {
    let report = reconcile_with_balances(
        engine_with_equity(Decimal::from(100)),
        Ok(vec![balance(
            "USDT",
            Decimal::from(80),
            Some(Decimal::from(80)),
        )]),
    )
    .await;

    assert!(report.complete);
    assert!(!report.healthy);
    assert_eq!(
        report
            .balance_report
            .expect("balance report")
            .difference_usd,
        Some(Decimal::from(20))
    );
}

#[tokio::test]
async fn balance_reconciliation_is_incomplete_without_nonzero_asset_valuation() {
    let report = reconcile_with_balances(
        engine_with_equity(Decimal::from(100)),
        Ok(vec![balance("BTC", Decimal::ONE, None)]),
    )
    .await;

    assert!(!report.complete);
    assert!(!report.healthy);
    let balances = report.balance_report.expect("balance report");
    assert!(!balances.complete);
    assert_eq!(balances.missing_valuations, vec!["client=0 asset=BTC"]);
}

#[test]
fn recent_fill_reconciliation_detects_unaccounted_exchange_fill() {
    let order_id = OrderId("order-1".to_string());
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
            client_index: 0,
            venue: Some(VenueId::POLYMARKET),
            account_id: None,
            open_orders: Ok(Vec::new()),
            balances: None,
            positions: None,
            recent_fills: Some(Ok(vec![ports::AccountFill {
                fill_id: "fill-1".to_string(),
                order_id: order_id.clone(),
                symbol: Symbol::new("123"),
                side: Side::Buy,
                price: Price(Decimal::new(5, 1)),
                quantity: Quantity(Decimal::ONE),
                fee: None,
                timestamp: 1,
            }])),
            ..Default::default()
        }],
    };

    let missing = reconcile_recent_fills(&snapshot, &HashMap::new());
    assert!(missing.complete);
    assert!(!missing.healthy);
    assert_eq!(missing.exchange_only_fill_ids, vec!["order-1:fill-1"]);

    let processed = HashMap::from([(
        order_id,
        std::collections::HashSet::from(["fill-1".to_string()]),
    )]);
    let matched = reconcile_recent_fills(&snapshot, &processed);
    assert!(matched.healthy);
}

#[tokio::test]
async fn live_reconciliation_is_incomplete_without_positions_and_recent_fills() {
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control =
        ExecutionControlHandle::new(engine_with_equity(Decimal::ZERO), Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("control command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BINANCE),
                        account_id: None,
                        open_orders: Ok(Vec::new()),
                        balances: Some(Ok(Vec::new())),
                        positions: None,
                        recent_fills: None,
                        ..Default::default()
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.reconcile(true).await.expect("reconcile");
    worker.await.expect("worker task");

    assert!(!report.complete);
    assert!(!report.healthy);
    assert!(report
        .position_report
        .expect("position report")
        .client_errors
        .iter()
        .any(|error| error.contains("does not support")));
}

#[test]
fn position_reconciliation_detects_exchange_only_and_quantity_mismatch() {
    let token_a = Symbol::new("111");
    let token_b = Symbol::new("222");
    let local = HashMap::from([(
        token_a.clone(),
        ports::Position {
            symbol: token_a.clone(),
            quantity: Quantity(Decimal::from(2)),
            avg_price: Price(Decimal::new(45, 2)),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    )]);
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![crate::execution_worker::ClientReconcileSnapshot {
            client_index: 0,
            venue: Some(VenueId::POLYMARKET),
            account_id: None,
            open_orders: Ok(Vec::new()),
            balances: None,
            positions: Some(Ok(vec![
                ports::Position {
                    symbol: token_a.clone(),
                    quantity: Quantity(Decimal::from(3)),
                    avg_price: Price(Decimal::new(45, 2)),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
                ports::Position {
                    symbol: token_b.clone(),
                    quantity: Quantity(Decimal::ONE),
                    avg_price: Price(Decimal::new(55, 2)),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
            ])),
            recent_fills: None,
            ..Default::default()
        }],
    };

    let report = reconcile_positions(&snapshot, &local).expect("position report");

    assert!(report.complete);
    assert!(!report.healthy);
    assert_eq!(report.exchange_only, vec![token_b]);
    assert_eq!(report.quantity_mismatch.len(), 1);
    assert_eq!(report.quantity_mismatch[0].symbol, token_a);
}

#[test]
fn position_reconciliation_keeps_polymarket_local_only_with_unsupported_other_venue() {
    let token = Symbol::new("123456789");
    let local = HashMap::from([(
        token.clone(),
        ports::Position {
            symbol: token.clone(),
            quantity: Quantity(Decimal::ONE),
            avg_price: Price(Decimal::new(50, 2)),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    )]);
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 0,
                venue: Some(VenueId::POLYMARKET),
                account_id: None,
                open_orders: Ok(Vec::new()),
                balances: None,
                positions: Some(Ok(Vec::new())),
                recent_fills: None,
                ..Default::default()
            },
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 1,
                venue: Some(VenueId::BINANCE),
                account_id: None,
                open_orders: Ok(Vec::new()),
                balances: None,
                positions: None,
                recent_fills: None,
                ..Default::default()
            },
        ],
    };

    let report = reconcile_positions(&snapshot, &local).expect("position report");

    assert!(!report.complete);
    assert!(!report.healthy);
    assert_eq!(report.local_only, vec![token]);
    assert!(report.client_errors.iter().any(|error| {
        error.contains("client=1")
            && error.contains("venue=BINANCE")
            && error.contains("does not support")
    }));
}

#[test]
fn position_reconciliation_fails_incomplete_when_local_venue_is_ambiguous() {
    let symbol = Symbol::new("BTCUSDT");
    let local = HashMap::from([(
        symbol.clone(),
        ports::Position {
            symbol,
            quantity: Quantity(Decimal::ONE),
            avg_price: Price(Decimal::from(100)),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    )]);
    let snapshot = WorkerReconcileSnapshot {
        clients: vec![
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 0,
                venue: Some(VenueId::POLYMARKET),
                account_id: None,
                open_orders: Ok(Vec::new()),
                balances: None,
                positions: Some(Ok(Vec::new())),
                recent_fills: None,
                ..Default::default()
            },
            crate::execution_worker::ClientReconcileSnapshot {
                client_index: 1,
                venue: Some(VenueId::BINANCE),
                account_id: Some(hft_core::AccountId("binance-main".to_string())),
                open_orders: Ok(Vec::new()),
                balances: None,
                positions: None,
                recent_fills: None,
                ..Default::default()
            },
        ],
    };

    let report = reconcile_positions(&snapshot, &local).expect("position report");

    assert!(!report.complete);
    assert!(!report.healthy);
    assert!(report.local_only.is_empty());
    assert!(report
        .client_errors
        .iter()
        .any(|error| error.contains("account=binance-main")));
    assert!(report
        .client_errors
        .iter()
        .any(|error| error.contains("cannot safely attribute")));
}

#[tokio::test]
async fn account_inspection_requests_balances_positions_and_recent_fills() {
    let engine = Arc::new(Mutex::new(Engine::new(EngineConfig::default())));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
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
                    .send(WorkerReconcileSnapshot::default())
                    .expect("send inspection snapshot");
            }
            _ => panic!("unexpected control command"),
        }
    });

    control.inspect_account().await.expect("inspect account");
    worker.await.expect("worker task");
}

#[tokio::test]
async fn reconcile_false_flags_unbound_queued_pending_new_as_exchange_only() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(10_000)));
    let now = hft_core::now_micros();
    let envelope = ports::OrderIntentEnvelope::new(
        ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: hft_core::OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: hft_core::TimeInForce::GTC,
                strategy_id: "test".into(),
            },
            Some(VenueId::BINANCE),
        ),
        ports::OrderIntentLifecycle::new(now, u64::MAX),
    )
    .with_client_order_id("cid-unbound-queued")
    .with_account_id(AccountId("binance-main".into()));
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: now,
        })
        .unwrap();
    assert!(engine
        .account_ledger()
        .order_by_client("cid-unbound-queued")
        .unwrap()
        .order_id
        .is_none());

    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BINANCE),
                        account_id: Some(AccountId("binance-main".into())),
                        open_orders: Ok(vec![ports::OpenOrder {
                            order_id: OrderId("ex-unbound-1".into()),
                            client_order_id: Some("cid-unbound-queued".into()),
                            symbol: Symbol::new("BTCUSDT"),
                            side: Side::Buy,
                            order_type: hft_core::OrderType::Limit,
                            original_quantity: Quantity(Decimal::ONE),
                            remaining_quantity: Quantity(Decimal::ONE),
                            filled_quantity: Quantity::zero(),
                            price: Some(Price(Decimal::from(100))),
                            status: OrderStatus::Accepted,
                            created_at: 1,
                            updated_at: 1,
                        }]),
                        balances: None,
                        positions: None,
                        recent_fills: None,
                        ..Default::default()
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.reconcile(false).await.expect("reconcile");
    assert!(report.complete);
    assert!(
        !report.healthy,
        "unbound queued PendingNew must not reconcile cleanly against a live exchange order"
    );
    assert_eq!(
        report.order_report.exchange_only,
        vec![OrderId("ex-unbound-1".into())]
    );
    worker.await.expect("worker task");
}

#[tokio::test]
async fn reconcile_true_flags_duplicate_or_ghost_exchange_order_sharing_client_id() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(1_000)));
    seed_admitted_open_order(
        &mut engine,
        SeedOrderSpec {
            order_id: OrderId("ex-real".into()),
            client_order_id: "cid-shared",
            account_id: Some(AccountId("binance-main".into())),
            venue: Some(VenueId::BINANCE),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            qty: Quantity(Decimal::ONE),
            limit_price: Price(Decimal::from(100)),
            strategy_id: "test",
        },
    );
    let engine = Arc::new(Mutex::new(engine));
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine, Some(worker_tx), true);
    let worker = tokio::spawn(async move {
        let make_order = |oid: &str| ports::OpenOrder {
            order_id: OrderId(oid.into()),
            client_order_id: Some("cid-shared".into()),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            order_type: hft_core::OrderType::Limit,
            original_quantity: Quantity(Decimal::ONE),
            remaining_quantity: Quantity(Decimal::ONE),
            filled_quantity: Quantity::zero(),
            price: Some(Price(Decimal::from(100))),
            status: OrderStatus::Accepted,
            created_at: 1,
            updated_at: 1,
        };
        match worker_rx.recv().await.expect("reconcile command") {
            ControlCommand::Reconcile { reply, .. } => reply
                .send(WorkerReconcileSnapshot {
                    clients: vec![crate::execution_worker::ClientReconcileSnapshot {
                        client_index: 0,
                        venue: Some(VenueId::BINANCE),
                        account_id: Some(AccountId("binance-main".into())),
                        open_orders: Ok(vec![make_order("ex-real"), make_order("ex-ghost")]),
                        balances: Some(Ok(vec![balance(
                            "USD",
                            Decimal::from(1_000),
                            Some(Decimal::from(1_000)),
                        )])),
                        positions: Some(Ok(Vec::new())),
                        recent_fills: Some(Ok(Vec::new())),
                        asset_inventory_capability: Some(
                            ports::AssetInventoryCapability::PositionSnapshotRequired,
                        ),
                        ..Default::default()
                    }],
                })
                .expect("send reconciliation"),
            _ => panic!("unexpected control command"),
        }
    });

    let report = control.reconcile(true).await.expect("reconcile");
    assert!(report.complete);
    assert!(
        !report.healthy,
        "duplicate/ghost exchange order sharing client_order_id must fail full reconcile(true)"
    );
    assert_eq!(
        report.order_report.exchange_only,
        vec![OrderId("ex-ghost".into())]
    );
    worker.await.expect("worker task");
}
