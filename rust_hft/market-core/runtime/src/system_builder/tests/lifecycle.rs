#![allow(unused_imports)]
use super::super::venue_validation::*;
use super::super::*;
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

#[tokio::test]
async fn live_runtime_reconciles_before_starting_engine_loop() {
    let mut config = SystemConfig {
        venues: vec![live_venue_config()],
        strategies: vec![configured_strategy()],
        ..Default::default()
    };
    config.engine.reconcile_interval_ms = 0;
    let mut runtime = SystemBuilder::new(config)
        .register_execution_client_with_venue(
            AuthoritativeBalanceClient {
                equity_usd: Decimal::from(100),
                open_orders: Vec::new(),
                ..Default::default()
            },
            VenueId::MOCK,
        )
        .build();

    let error = runtime
        .start()
        .await
        .expect_err("mismatched live equity must block startup");

    assert!(error
        .to_string()
        .contains("initial live reconciliation failed"));
    assert_eq!(
        runtime.engine.lock().await.trading_mode(),
        engine::TradingMode::Paused
    );
    assert!(runtime.execution_worker_tasks.is_empty());
}

#[tokio::test]
async fn live_shutdown_requires_complete_and_accounted_recent_fills() {
    for case in [0, 1, 2] {
        let mut config = SystemConfig {
            venues: vec![live_venue_config()],
            ..Default::default()
        };
        config.engine.reconcile_interval_ms = 0;
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recent_fills = match case {
            0 => None,
            1 => Some(vec![ports::AccountFill {
                fill_id: "late-closed-fill".into(),
                order_id: hft_core::OrderId("closed-venue-order".into()),
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                price: Price(Decimal::from(60)),
                quantity: Quantity(Decimal::ONE),
                fee: None,
                timestamp: now_micros(),
            }]),
            _ => Some(Vec::new()),
        };
        let mut runtime = SystemBuilder::new(config)
            .register_execution_client_with_key(
                AuthoritativeBalanceClient {
                    equity_usd: Decimal::ZERO,
                    open_orders: Vec::new(),
                    recent_fills,
                    fill_reads: Arc::clone(&reads),
                },
                VenueId::MOCK,
                Some(AccountId("shutdown-test".into())),
            )
            .build();
        runtime.start().await.unwrap();
        let result = runtime.stop().await;
        if case < 2 {
            assert!(result.is_err(), "empty open-orders cannot prove missing or unaccounted recent fills are safe to discard");
            assert!(runtime.engine.lock().await.get_statistics().is_running);
            assert!(!runtime.execution_worker_tasks.is_empty());
            assert!(runtime
                .execution_worker_tasks
                .iter()
                .any(|task| !task.is_finished()));
            runtime.engine.lock().await.stop();
            for task in runtime.tasks.drain(..) {
                task.abort();
                let _ = task.await;
            }
            runtime.abort_execution_workers().await;
        } else {
            result.expect("complete consistent readback permits shutdown");
            assert!(!runtime.engine.lock().await.get_statistics().is_running);
            assert!(runtime.execution_worker_tasks.is_empty());
        }
        assert!(
            reads.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "live shutdown must inspect recent closed fills"
        );
    }
}

#[tokio::test]
async fn no_strategy_live_runtime_starts_paused_for_operator_recovery() {
    let mut config = SystemConfig {
        venues: vec![live_venue_config()],
        ..Default::default()
    };
    config.engine.reconcile_interval_ms = 0;
    let mut runtime = SystemBuilder::new(config)
        .register_execution_client_with_venue(
            AuthoritativeBalanceClient {
                equity_usd: Decimal::ZERO,
                open_orders: Vec::new(),
                recent_fills: Some(Vec::new()),
                ..Default::default()
            },
            VenueId::MOCK,
        )
        .build();

    runtime
        .start()
        .await
        .expect("no-strategy recovery control must start fail-closed");

    assert_eq!(
        runtime.engine.lock().await.trading_mode(),
        engine::TradingMode::Paused
    );
    assert!(!runtime.execution_worker_tasks.is_empty());
    runtime
        .stop()
        .await
        .expect("operator runtime stops cleanly");
}

#[tokio::test]
async fn no_strategy_polymarket_runtime_keeps_exchange_only_orders_in_paused_recovery() {
    let mut config = SystemConfig {
        venues: vec![live_venue_config()],
        ..Default::default()
    };
    config.engine.reconcile_interval_ms = 0;
    let external_order = OpenOrder {
        order_id: hft_core::OrderId("external-venue-order".to_string()),
        client_order_id: None,
        symbol: Symbol::new("123"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        original_quantity: Quantity(Decimal::from(5)),
        remaining_quantity: Quantity(Decimal::from(5)),
        filled_quantity: Quantity(Decimal::ZERO),
        price: Some(Price(Decimal::new(5, 1))),
        status: ports::OrderStatus::Accepted,
        created_at: 1,
        updated_at: 1,
    };
    let mut runtime = SystemBuilder::new(config)
        .register_execution_client_with_venue(
            AuthoritativeBalanceClient {
                equity_usd: Decimal::from(100),
                open_orders: vec![external_order],
                ..Default::default()
            },
            VenueId::POLYMARKET,
        )
        .build();

    runtime
        .start()
        .await
        .expect("exchange-only order must remain available to paused operator recovery");

    assert_eq!(
        runtime.engine.lock().await.trading_mode(),
        engine::TradingMode::Paused
    );
    assert!(!runtime.execution_worker_tasks.is_empty());
    runtime
        .stop()
        .await
        .expect_err("shutdown remains fail-closed until the external order is canceled");
}

#[tokio::test]
async fn quotes_only_config_does_not_start_execution_workers() {
    let config = SystemConfig {
        quotes_only: true,
        ..SystemConfig::default()
    };
    let mut runtime = SystemBuilder::new(config).build();

    runtime.start().await.expect("quotes-only runtime starts");
    assert!(runtime.execution_worker_tasks.is_empty());
    assert!(runtime.exec_control_tx.is_none());
    runtime.stop().await.expect("quotes-only runtime stops");
}

#[cfg(not(feature = "adapter-binance-data"))]
#[tokio::test]
async fn missing_market_data_feature_rejects_manual_plan_before_start() {
    let config = SystemConfig {
        quotes_only: true,
        ..Default::default()
    };
    let mut runtime = SystemBuilder::new(config)
        .register_market_instrument_plan(
            VenueType::Binance,
            "binance-quotes".into(),
            vec![InstrumentSpec::crypto_spot(
                Symbol::new("BTCUSDT"),
                VenueId::BINANCE,
            )],
        )
        .build();
    let result = runtime.start().await;
    if result.is_ok() {
        runtime
            .stop()
            .await
            .expect("stop incorrectly started runtime");
    }
    let error = result.expect_err("manual quote plan needs a compiled data adapter");
    assert!(error.to_string().contains("binance-quotes"));
    assert!(error.to_string().contains("adapter-binance-data"));
    assert!(runtime.tasks.is_empty());
    assert!(runtime.adapter_bridge.is_none());
    assert!(runtime.execution_worker_tasks.is_empty());
    assert!(runtime.exec_control_tx.is_none());
}

#[cfg(all(
    feature = "adapter-binance-execution",
    not(feature = "adapter-binance-data")
))]
#[tokio::test]
async fn execution_only_account_control_skips_implicit_market_plan() {
    for catalog in [Vec::new(), vec![InstrumentId::new("BTCUSDT@BINANCE")]] {
        let mut venue = live_venue_config();
        venue.execution_mode = Some("Paper".into());
        venue.simulate_execution = true;
        venue.symbol_catalog = catalog;
        let config = SystemConfig {
            venues: vec![venue],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .auto_register_adapters_strict()
            .expect("account control needs no quote feature or implicit quote plan");
        assert!(builder.market_stream_plans.is_empty());
        assert_eq!(builder.execution_clients.len(), 1);
        let mut runtime = builder.build();
        runtime.start().await.expect("account control starts");
        assert!(runtime.exec_control_tx.is_some());
        runtime.stop().await.expect("account control stops");
    }
}

#[tokio::test]
async fn market_data_planning_rejection_survives_runtime_and_ipc_clone() {
    let mut binance = live_venue_config();
    binance.simulate_execution = true;
    let mut bybit = binance.clone();
    bybit.name = "bybit-control".into();
    bybit.venue_type = VenueType::Bybit;
    let config = SystemConfig {
        venues: vec![binance, bybit],
        router: Some(ports::RouterConfig::SameVenue {
            default_venue: "unknown-market-data-venue".into(),
        }),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .auto_register_adapters();
    assert!(builder.market_data_planning_error.is_some());
    let mut runtime = builder.build();
    let error = runtime
        .start()
        .await
        .expect_err("invalid data route fails closed");
    assert!(error.to_string().contains("unknown-market-data-venue"));
    assert!(runtime.tasks.is_empty());
    assert!(runtime.execution_worker_tasks.is_empty());
    assert!(runtime.exec_control_tx.is_none());
    assert!(runtime.adapter_bridge.is_none());
}

#[tokio::test]
async fn initial_trading_mode_paused_keeps_engine_paused_after_start_with_strategy() {
    let mut config = SystemConfig {
        venues: vec![live_venue_config()],
        strategies: vec![configured_strategy()],
        ..Default::default()
    };
    config.engine.reconcile_interval_ms = 0;
    let mut runtime = SystemBuilder::new(config)
        .with_initial_trading_mode(InitialTradingMode::Paused)
        .register_execution_client_with_venue(
            AuthoritativeBalanceClient {
                equity_usd: Decimal::ZERO,
                open_orders: Vec::new(),
                recent_fills: Some(Vec::new()),
                ..Default::default()
            },
            VenueId::MOCK,
        )
        .build();

    assert_eq!(runtime.initial_trading_mode(), InitialTradingMode::Paused);
    runtime
        .start()
        .await
        .expect("initial paused runtime starts cleanly");
    assert_eq!(
        runtime.engine.lock().await.trading_mode(),
        engine::TradingMode::Paused,
        "InitialTradingMode::Paused must keep Engine paused after startup reconciliation"
    );
    assert!(
        !runtime.execution_worker_tasks.is_empty(),
        "execution workers must stay connected while paused for operator ResumeTrading"
    );
    runtime.stop().await.expect("paused runtime stops cleanly");
}

#[tokio::test]
async fn engine_event_loop_renotifies_on_try_lock_contention_and_drains_full_batch_without_sleep() {
    let mut eng = engine::Engine::new(engine::EngineConfig {
        max_events_per_cycle: 2,
        ..Default::default()
    });
    let ingester = eng.create_event_ingester_pair();
    let market_reader = eng.market_reader();
    let engine_arc = Arc::new(tokio::sync::Mutex::new(eng));
    let notify = Arc::new(tokio::sync::Notify::new());
    let wakeup_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let loop_task = tokio::spawn(
        super::super::runtime_lifecycle::engine_event_loop_with_spin(
            Arc::clone(&engine_arc),
            Arc::clone(&notify),
            Arc::clone(&wakeup_flag),
            0,
        ),
    );

    // Hold the engine mutex, push 5 market events (> max_events_per_cycle = 2), and notify
    // while locked so the loop hits `try_lock() -> Err(_)` and must re-notify instead of
    // dropping the permit into a sleep!
    let guard = engine_arc.lock().await;
    let now = now_micros();
    for seq in 1..=5_u64 {
        ingester
            .lock()
            .unwrap()
            .ingest(ports::MarketEvent::Snapshot(ports::MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: now + seq,
                bids: vec![ports::BookLevel {
                    price: Price(Decimal::from(50_000 + seq as i64)),
                    quantity: Quantity(Decimal::ONE),
                }],
                asks: vec![ports::BookLevel {
                    price: Price(Decimal::from(50_001 + seq as i64)),
                    quantity: Quantity(Decimal::ONE),
                }],
                sequence: seq,
                source_venue: Some(VenueId::BINANCE),
                timestamps: Default::default(),
                provider_identity: None,
                is_synthetic: false,
            }))
            .expect("ingest succeeds");
    }
    notify.notify_one();
    tokio::task::yield_now().await;
    drop(guard);

    // Wait briefly — all 5 events (3 ticks of max_events_per_cycle=2) must drain well within 50ms!
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
    loop {
        let view = market_reader.load();
        let seq = view
            .get_orderbook(&VenueSymbol::new(VenueId::BINANCE, Symbol::new("BTCUSDT")))
            .map(|ob| ob.sequence);
        if seq == Some(5) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected final seq=5 promptly without dropped wakeup, got {seq:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    engine_arc.lock().await.stop();
    notify.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), loop_task).await;
}
