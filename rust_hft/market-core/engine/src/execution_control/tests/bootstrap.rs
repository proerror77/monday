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

#[tokio::test]
async fn pristine_polymarket_account_bootstrap_imports_pusd_cash_and_positions() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_portfolio_manager(Box::new(TestPortfolio::default()));
    let engine = Arc::new(Mutex::new(engine));
    let control = ExecutionControlHandle::new(engine.clone(), None, false);

    assert!(control
        .bootstrap_pristine_account(&polymarket_account_snapshot(Vec::new()))
        .await
        .expect("bootstrap Polymarket account"));

    let account = engine.lock().await.get_account_view();
    assert_eq!(account.cash_balance, Decimal::from(80));
    assert_eq!(account.positions.len(), 1);
    assert_eq!(account.unrealized_pnl, Decimal::new(10, 2));
    assert_eq!(account.high_water_mark, account.equity());
    assert!(account.session_start_us > 0);
    drop(account);
    let state = engine.lock().await.export_portfolio_state();
    assert!(state
        .processed_fill_ids
        .get(&OrderId("historical-order-1".to_string()))
        .is_some_and(|ids| ids.contains("historical-fill-1")));

    assert!(!control
        .bootstrap_pristine_account(&polymarket_account_snapshot(Vec::new()))
        .await
        .expect("non-pristine portfolio must not be overwritten"));
}

#[tokio::test]
async fn pristine_bootstrap_with_stream_markers_reconciles_before_resume() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
    engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::new()));
    let (queues, mut worker) = crate::create_execution_queues(crate::ExecutionQueueConfig {
        batch_size: 1,
        ..Default::default()
    });
    engine.set_execution_queues(queues);
    worker
        .send_event(ExecutionEvent::ConnectionStatus {
            connected: true,
            timestamp: hft_core::now_micros(),
        })
        .unwrap();
    worker
        .send_event(ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 42,
            connected: true,
            timestamp: hft_core::now_micros(),
        })
        .unwrap();
    let engine = Arc::new(Mutex::new(engine));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let control = ExecutionControlHandle::new(engine.clone(), Some(tx), false);
    let mut snapshot = polymarket_account_snapshot(Vec::new());
    snapshot.clients[0]
        .positions
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()[0]
        .unrealized_pnl = Decimal::ZERO;
    assert!(control.bootstrap_pristine_account(&snapshot).await.unwrap());
    assert_eq!(worker.try_receive_applied_execution_stream(), Some(42));
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Paused);
    engine.lock().await.resume_trading();
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Paused);
    let responder = tokio::spawn(async move {
        let Some(ControlCommand::Reconcile { reply, .. }) = rx.recv().await else {
            panic!("expected complete readback request");
        };
        reply.send(snapshot).unwrap();
    });
    let report = control.reconcile(true).await.unwrap();
    responder.await.unwrap();
    assert!(report.complete && report.healthy, "{report:?}");
    control.resume_trading().await.unwrap();
    assert_eq!(engine.lock().await.trading_mode(), TradingMode::Normal);
}

#[tokio::test]
async fn bootstrap_cannot_erase_queued_or_prior_recovery_risk() {
    for recovering in [false, true] {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
        engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::new()));
        let (queues, _worker) =
            crate::create_execution_queues(crate::ExecutionQueueConfig::default());
        engine.set_execution_queues(queues);
        if recovering {
            engine.import_oms_state(HashMap::new());
        } else {
            let envelope = ports::OrderIntentEnvelope::new(
                ports::OrderIntent::crypto_spot(
                    ports::OrderIntentSpec {
                        symbol: Symbol::new("123"),
                        side: Side::Buy,
                        quantity: Quantity(Decimal::ONE),
                        order_type: hft_core::OrderType::Limit,
                        price: Some(Price(Decimal::ONE)),
                        time_in_force: hft_core::TimeInForce::GTC,
                        strategy_id: "bootstrap-risk".into(),
                    },
                    Some(VenueId::POLYMARKET),
                ),
                ports::OrderIntentLifecycle::new(hft_core::now_micros(), u64::MAX),
            );
            engine
                .submit_order_intent_envelope(envelope, hft_core::now_micros(), None)
                .unwrap();
        }
        let before_portfolio = engine.export_portfolio_state();
        let before_risk = engine.export_risk_reservations();
        let engine = Arc::new(Mutex::new(engine));
        let control = ExecutionControlHandle::new(engine.clone(), None, false);
        assert!(!control
            .bootstrap_pristine_account(&polymarket_account_snapshot(Vec::new()))
            .await
            .unwrap());
        let engine = engine.lock().await;
        assert_eq!(engine.export_risk_reservations(), before_risk);
        assert_eq!(
            serde_json::to_value(engine.export_portfolio_state()).unwrap(),
            serde_json::to_value(before_portfolio).unwrap()
        );
    }
}

#[tokio::test]
async fn bootstrap_applies_order_reports_before_deciding_the_account_is_pristine() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
    engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::new()));
    let (queues, mut worker) = crate::create_execution_queues(crate::ExecutionQueueConfig {
        batch_size: 1,
        ..Default::default()
    });
    engine.set_execution_queues(queues);
    worker
        .send_event(ExecutionEvent::ExecutionStreamSynchronized {
            stream_id: 43,
            connected: true,
            timestamp: hft_core::now_micros(),
        })
        .unwrap();
    worker
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("unbound".into()),
            client_order_id: Some("unbound-client".into()),
            account_id: Some(hft_core::AccountId("polymarket-main".into())),
            symbol: Symbol::new("123"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::ONE)),
            arrival_price: None,
            timestamp: hft_core::now_micros(),
            venue: Some(VenueId::POLYMARKET),
            strategy_id: "unbound".into(),
        })
        .unwrap();
    let engine = Arc::new(Mutex::new(engine));
    let control = ExecutionControlHandle::new(engine.clone(), None, false);
    assert!(!control
        .bootstrap_pristine_account(&polymarket_account_snapshot(Vec::new()))
        .await
        .unwrap());
    let engine = engine.lock().await;
    assert!(engine
        .export_oms_state()
        .contains_key(&OrderId("unbound".into())));
    assert_eq!(
        engine.export_portfolio_state().account_view.cash_balance,
        Decimal::ZERO
    );
    assert!(!engine.risk_reservations.is_ready());
}

#[tokio::test]
async fn account_bootstrap_is_polymarket_only_and_refuses_exchange_open_orders() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_portfolio_manager(Box::new(TestPortfolio::default()));
    let control = ExecutionControlHandle::new(Arc::new(Mutex::new(engine)), None, false);

    let mut other_venue = polymarket_account_snapshot(Vec::new());
    other_venue.clients[0].venue = Some(VenueId::MOCK);
    assert!(!control
        .bootstrap_pristine_account(&other_venue)
        .await
        .expect("other venues are not eligible for bootstrap"));

    let token = Symbol::new("112548421964662546558474258688565408276");
    let open_order = ports::OpenOrder {
        order_id: OrderId("venue-order-1".to_string()),
        client_order_id: Some("monday-order-1".to_string()),
        symbol: token,
        side: Side::Buy,
        order_type: hft_core::OrderType::Limit,
        original_quantity: Quantity(Decimal::ONE),
        remaining_quantity: Quantity(Decimal::ONE),
        filled_quantity: Quantity::zero(),
        price: Some(Price(Decimal::new(50, 2))),
        status: OrderStatus::Accepted,
        created_at: 1,
        updated_at: 1,
    };
    let error = control
        .bootstrap_pristine_account(&polymarket_account_snapshot(vec![open_order]))
        .await
        .expect_err("exchange-open orders must block bootstrap");
    assert!(error.to_string().contains("exchange-open orders"));
}
