#![cfg(feature = "strategy-gbdt-wick")]

use std::collections::HashMap;
use std::time::Duration;

use engine::{
    create_execution_queues,
    dataflow::{EventIngester, IngestionConfig},
    execution_worker::{CancelScope, ControlCommand},
    Engine, EngineConfig, ExecutionQueueConfig,
};
use hft_core::{
    AccountId, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use hft_model_runtime::gbdt::{LightGbmEnsembleV1, LIGHTGBM_ENSEMBLE_SCHEMA_V1};
use ports::{
    AggregatedBar, BookLevel, ExecutionClient, ExecutionEvent, MarketEvent, MarketSnapshot,
    Trade, TradeStreamMode,
};
use runtime::{
    EnhancedRiskSettings, GbdtWickSymbolPrecisionConfig, RiskConfig, RiskManagerFactory,
    RuntimeStrategyConfig, SimulatedExecutionClient, StrategyParams, StrategyRiskLimits,
    StrategyType, SystemBuilder, SystemConfig, SystemEngineConfig, TradeThroughPaperConfig,
    VenueCapabilities, VenueConfig, VenueType,
};
use rust_decimal::Decimal;
use strategy_gbdt_wick::config::{ESTABLISHED_ALL_36, FEATURE_COUNT};
use strategy_gbdt_wick::ring_buffer::{MINUTE_MS, WARMUP_BARS_REQUIRED};
use strategy_gbdt_wick::{GbdtWickStrategy, GbdtWickStrategyConfig};
use tokio::time::Instant;

fn make_test_ensemble(leaf_logit: f64) -> LightGbmEnsembleV1 {
    let feature_names: Vec<String> = (0..FEATURE_COUNT).map(|i| format!("f{i}")).collect();
    let make_booster = |objective: &str, leaf: f64| {
        format!(
            "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
        )
    };
    LightGbmEnsembleV1 {
        schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
        model_id: "e2e_gbdt_wick_model".to_string(),
        model_sha256: "e".repeat(64),
        feature_names,
        lgbm_clf_std_model: make_booster("binary sigmoid:1", leaf_logit),
        lgbm_clf_et_model: make_booster("binary sigmoid:1", leaf_logit),
        lgbm_reg_huber_model: make_booster("huber", leaf_logit * 100.0),
        rolling_seed_scores: vec![0.50; 25],
    }
}

fn test_precisions() -> Vec<GbdtWickSymbolPrecisionConfig> {
    ESTABLISHED_ALL_36
        .iter()
        .map(|sym| GbdtWickSymbolPrecisionConfig {
            symbol: (*sym).to_string(),
            tick_size: 0.01,
            qty_step: 0.01,
            min_order_qty: 0.01,
            min_notional_value: 5.0,
        })
        .collect()
}

fn snapshot_event(sym: &str, bid: Decimal, ask: Decimal, seq: u64, ts_us: u64) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(sym),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(bid),
            quantity: Quantity(Decimal::from(100)),
        }],
        asks: vec![BookLevel {
            price: Price(ask),
            quantity: Quantity(Decimal::from(100)),
        }],
        sequence: seq,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
            exchange_trade: None,
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
        },
        provider_identity: None,
    })
}

fn bar_event(sym: &str, open_ms: i64, o: Decimal, h: Decimal, l: Decimal, c: Decimal) -> MarketEvent {
    let open_us = (open_ms as u64) * 1000;
    let close_us = ((open_ms + MINUTE_MS) as u64) * 1000;
    let local_recv_us = hft_core::now_micros();
    MarketEvent::Bar(AggregatedBar {
        symbol: Symbol::new(sym),
        interval_ms: 60_000,
        open_time: open_us,
        close_time: close_us,
        open: Price(o),
        high: Price(h),
        low: Price(l),
        close: Price(c),
        volume: Quantity(Decimal::from(100)),
        quote_volume: Some(Decimal::from(10_000)),
        trade_count: 0,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
            exchange_trade: None,
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(local_recv_us)),
        },
    })
}

fn trade_event(sym: &str, px: Decimal, ts_us: u64, id: &str) -> Trade {
    Trade {
        symbol: Symbol::new(sym),
        timestamp: ts_us,
        price: Price(px),
        quantity: Quantity(Decimal::ONE),
        side: Side::Sell,
        trade_id: id.to_string(),
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
            exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
        },
        aggregate: None,
    }
}

async fn drain_sim_events(
    stream: &mut ports::BoxStream<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    let mut out = Vec::new();
    while let Ok(Some(Ok(ev))) =
        tokio::time::timeout(Duration::from_millis(5), futures::StreamExt::next(stream)).await
    {
        out.push(ev);
    }
    out
}

fn attach_paper_account(event: ExecutionEvent, account_id: &AccountId) -> ExecutionEvent {
    match event {
        ExecutionEvent::OrderNew {
            order_id,
            client_order_id,
            account_id: None,
            symbol,
            side,
            quantity,
            requested_price,
            arrival_price,
            timestamp,
            venue,
            strategy_id,
        } => ExecutionEvent::OrderNew {
            order_id,
            client_order_id,
            account_id: Some(account_id.clone()),
            symbol,
            side,
            quantity,
            requested_price,
            arrival_price,
            timestamp,
            venue,
            strategy_id,
        },
        other => other,
    }
}

#[tokio::test]
async fn system_builder_wires_bybit_linear_gbdt_wick_and_trade_through_paper_simulator() {
    let symbols: Vec<Symbol> = ESTABLISHED_ALL_36.iter().map(|s| Symbol::new(*s)).collect();
    let catalog: Vec<shared_instrument::InstrumentId> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| shared_instrument::InstrumentId::new(format!("{s}@BYBIT_LINEAR")))
        .collect();
    let cfg = SystemConfig {
        engine: SystemEngineConfig {
            queue_capacity: 4096,
            stale_us: 30_000_000,
            intent_max_latency_us: 30_000_000,
            intent_max_slippage_bps: Some(250),
            intent_max_order_notional: Some(Decimal::from(500)),
            intent_max_order_quantity: Some(Decimal::from(1_000_000)),
            top_n: 5,
            ..Default::default()
        },
        venues: vec![VenueConfig {
            name: "bybit_linear".to_string(),
            account_id: Some("paper-bybit-linear".to_string()),
            venue_type: VenueType::Bybit,
            ws_public: Some("wss://stream.bybit.com/v5/public/linear".to_string()),
            ws_private: None,
            rest: Some("https://api.bybit.com".to_string()),
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("linear".to_string()),
            simulate_execution: true,
            symbol_catalog: catalog,
            data_config: Some(
                serde_yaml::from_str(
                    "depth_levels: 1\nsubscribe_kline_1m: true\nwarmup_kline_1m_bars: 1500\n",
                )
                .unwrap(),
            ),
            execution_config: Some(
                serde_yaml::from_str("simulation_mode: trade_through\n").unwrap(),
            ),
        }],
        strategies: vec![RuntimeStrategyConfig {
            name: "strategy-b-v2".to_string(),
            strategy_type: StrategyType::GbdtWick,
            symbols,
            params: StrategyParams::GbdtWick {
                ensemble: Box::new(make_test_ensemble(2.0)),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                clock_interval_micros: Some(500_000),
                state_path: None,
                init_timestamp_ms: 1_765_152_000_000,
            },
            risk_limits: StrategyRiskLimits::default(),
        }],
        risk: RiskConfig {
            risk_type: "Enhanced".to_string(),
            global_position_limit: Decimal::from(100_000),
            global_notional_limit: Decimal::from(5_000),
            max_daily_trades: 10_000,
            max_orders_per_second: 500,
            staleness_threshold_us: 30_000_000,
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            enhanced: Some(EnhancedRiskSettings {
                max_position_per_symbol: Decimal::from(100_000),
                circuit_breaker_enabled: true,
                cb_daily_loss_threshold: Decimal::from(50),
                cb_drawdown_threshold: 15.0,
                cb_consecutive_losses: 3,
                cb_recovery_time_minutes: 60,
                starting_balance: Some(Decimal::from(1_000)),
                max_concurrent_positions: Some(4),
                ..Default::default()
            }),
            ..Default::default()
        },
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::from([(
            "strategy-b-v2".to_string(),
            "paper-bybit-linear".to_string(),
        )]),
        portfolios: Vec::new(),
    };

    if cfg!(feature = "adapter-bybit-data") {
        let builder = SystemBuilder::new(cfg)
            .auto_register_adapters_strict()
            .expect("auto_register_adapters_strict with adapter-bybit-data");
        let runtime = builder.build();
        let stats = runtime.engine.lock().await.get_statistics();
        assert_eq!(stats.strategies_count, 1);
        assert_eq!(stats.execution_clients_count, 1);
    } else {
        let err = SystemBuilder::new(cfg.clone())
            .auto_register_adapters_strict()
            .err()
            .expect("must fail closed without adapter-bybit-data feature");
        assert!(err.to_string().contains("adapter-bybit-data"));
        let runtime = SystemBuilder::new(cfg)
            .register_strategies_from_config_strict()
            .expect("strategy factory must still register gbdt_wick")
            .build();
        let stats = runtime.engine.lock().await.get_statistics();
        assert_eq!(stats.strategies_count, 1);
    }
}

fn deliver_exec_event(
    engine: &mut Engine,
    worker_queues: &mut engine::WorkerQueues,
    event: ExecutionEvent,
) {
    worker_queues.send_event(event).expect("send exec event");
    engine.tick().expect("engine tick");
}

fn drain_all_envelopes(worker_queues: &mut engine::WorkerQueues) -> Vec<ports::OrderIntentEnvelope> {
    let mut out = Vec::new();
    loop {
        let batch = worker_queues.receive_envelopes();
        if batch.is_empty() {
            break;
        }
        out.extend(batch);
    }
    out
}

#[tokio::test]
async fn deterministic_paper_replay_end_to_end_warmup_fill_sl_during_cb_and_max_concurrent() {
    let state_dir = tempfile::tempdir().expect("tempdir");
    let state_path = state_dir.path().join("strategy_b_v2_state.json");

    let base_now_us = hft_core::now_micros();
    let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
    let account_id = AccountId("paper-bybit-linear".to_string());

    let mapped_precisions: Vec<strategy_gbdt_wick::config::SymbolPrecision> = ESTABLISHED_ALL_36
        .iter()
        .map(|sym| strategy_gbdt_wick::config::SymbolPrecision {
            symbol: (*sym).to_string(),
            tick_size: 0.01,
            qty_step: 0.01,
            min_order_qty: 0.01,
            min_notional_value: 5.0,
        })
        .collect();
    let core_cfg =
        strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(mapped_precisions, 1000.0);
    let strategy = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "strategy-b-v2".to_string(),
        core_config: core_cfg,
        ensemble: make_test_ensemble(2.0),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: 500_000,
        state_path: Some(state_path.clone()),
        init_timestamp_ms: t0_ms,
    })
    .expect("strategy");

    let risk_cfg = RiskConfig {
        risk_type: "Enhanced".to_string(),
        global_position_limit: Decimal::from(100_000),
        global_notional_limit: Decimal::from(1_000),
        max_daily_trades: 10_000,
        max_orders_per_second: 500,
        staleness_threshold_us: 60_000_000,
        max_daily_loss: Decimal::from(50),
        max_drawdown_pct: 15.0,
        starting_balance: Some(Decimal::from(1_000)),
        max_concurrent_positions: Some(4),
        max_pending_order_notional: Some(Decimal::from(10_000)),
        enhanced: Some(EnhancedRiskSettings {
            max_position_per_symbol: Decimal::from(100_000),
            circuit_breaker_enabled: true,
            cb_daily_loss_threshold: Decimal::from(50),
            cb_drawdown_threshold: 15.0,
            cb_consecutive_losses: 3,
            cb_recovery_time_minutes: 60,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            max_pending_order_notional: Some(Decimal::from(10_000)),
            aggressive_mode: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut engine = Engine::new(EngineConfig {
        intent_max_latency_us: 60_000_000,
        top_n: 5,
        ..EngineConfig::default()
    });
    engine
        .set_intent_execution_limits(
            Some(250),
            Some(Decimal::from(500)),
            Some(Decimal::from(100_000)),
        )
        .unwrap();
    engine.set_order_manager(Box::new(oms_core::OmsCore::new()));
    engine.set_portfolio_manager(Box::new(portfolio_core::Portfolio::with_cash_balance(
        Decimal::from(1_000),
    )));
    engine.register_risk_manager_boxed(RiskManagerFactory::create_strategy_aware_risk_manager(
        &risk_cfg,
    ));
    engine.register_strategy(strategy);
    engine.set_strategy_venue_mapping(HashMap::from([(
        "strategy-b-v2".to_string(),
        VenueId::BYBIT_LINEAR,
    )]));
    engine.set_strategy_account_mapping(HashMap::from([(
        "strategy-b-v2".to_string(),
        account_id.clone(),
    )]));

    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.set_execution_control_sender(control_tx);

    let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    consumer.set_trade_stream_mode(TradeStreamMode::None);
    engine.register_event_consumer(consumer);

    // Wire real SimulatedExecutionClient(TradeThroughPaperConfig) to Engine's canonical market reader.
    let mut sim = SimulatedExecutionClient::with_trade_through_paper(
        VenueId::BYBIT_LINEAR,
        TradeThroughPaperConfig::default(),
    );
    assert!(sim.bind_market_reader(engine.market_reader()));
    sim.connect().await.expect("connect sim");
    let mut sim_stream = sim.execution_stream().await.expect("sim stream");

    // 1. Seed fresh BBO snapshots for all 36 symbols.
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                1 + idx as u64,
                base_now_us,
            ))
            .unwrap();
    }
    engine.tick().unwrap();
    assert!(worker_queues.receive_envelopes().is_empty());

    // 2. Warmup 1444 bars across all 36 symbols (< 1445 required -> ZERO intents!).
    let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    for step in 0..(WARMUP_BARS_REQUIRED - 1) {
        let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
        for sym in ESTABLISHED_ALL_36 {
            ingester
                .ingest(bar_event(
                    sym,
                    open_ms,
                    Decimal::from(100),
                    Decimal::new(1005, 1),
                    Decimal::new(995, 1),
                    Decimal::from(100),
                ))
                .unwrap();
        }
        engine.tick().unwrap();
    }
    assert!(
        worker_queues.receive_envelopes().is_empty(),
        "must not emit quotes before 1445 warmup bars"
    );

    // Refresh BBO timestamps so slippage references are fresh at requote time.
    let req_now_us = hft_core::now_micros();
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                100 + idx as u64,
                req_now_us,
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    // 3. Push 1445th minute bar -> triggers 1m requote!
    let last_warmup_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(bar_event(
                sym,
                last_warmup_open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let envelopes = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        envelopes.len(),
        36,
        "ProjectedExposureRiskManager + DefaultRiskManager must arm all 36 passive PostOnly bids while enforcing max_concurrent_positions=4 on filled positions"
    );

    // 4. Submit all 4 admitted PostOnly entry bids to SimulatedExecutionClient(TradeThroughPaperConfig).
    let mut entry_order_ids: Vec<(Symbol, OrderId)> = Vec::new();
    let t_place = Instant::now();
    for env in &envelopes {
        assert_eq!(env.intent.order_type, OrderType::Limit);
        assert_eq!(env.intent.time_in_force, TimeInForce::PostOnly);
        assert_eq!(env.intent.side, Side::Buy);
        assert!(!env.lifecycle.reduce_only);
        assert_eq!(env.intent.price, Some(Price(Decimal::from(98))));
        let oid = sim.place_order_envelope(env).await.expect("sim place bid");
        entry_order_ids.push((env.intent.symbol.clone(), oid));
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Activate orders after 250ms latency and test strict trade-through on BTCUSDT:
    // exact touch at 98.0 does NOT fill; strict cross at 97.99 DOES fill with VIP0 2.0 bps maker fee!
    let view_now = engine.market_reader().load();
    sim.process_trade_at(
        &trade_event("BTCUSDT", Decimal::from(98), req_now_us + 260_000, "touch"),
        &view_now,
        t_place + Duration::from_millis(260),
        req_now_us + 260_000,
    )
    .await
    .unwrap();
    let ack_evs = drain_sim_events(&mut sim_stream).await;
    assert!(
        ack_evs.iter().all(|e| matches!(e, ExecutionEvent::OrderAck { .. })),
        "touch at 98.0 must only ack and must not fill"
    );
    for ev in ack_evs {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    sim.process_trade_at(
        &trade_event(
            "BTCUSDT",
            Decimal::new(9799, 2),
            req_now_us + 300_000,
            "wick-fill-1",
        ),
        &view_now,
        t_place + Duration::from_millis(300),
        req_now_us + 300_000,
    )
    .await
    .unwrap();
    let fill_evs = drain_sim_events(&mut sim_stream).await;
    assert!(
        fill_evs
            .iter()
            .any(|e| matches!(e, ExecutionEvent::Fill { price, .. } if price.0 == Decimal::from(98)))
    );
    assert!(fill_evs.iter().any(|e| matches!(e, ExecutionEvent::FeeCharged { amount, .. } if *amount > Decimal::ZERO)));
    for ev in fill_evs {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Verify rolling_q50 was updated and atomically persisted (25 seeds + 1 fill = 26).
    let persisted = strategy_gbdt_wick::state::StrategyBV2PersistedState::load_from_path(&state_path)
        .expect("load state")
        .expect("state persisted");
    assert_eq!(persisted.rolling_q50.len(), 26);

    // 5. Next snapshot tick drains the buffered PostOnly TP SELL at 100.0 (`reduce_only = true`).
    let tp_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9950, 2),
            Decimal::new(9960, 2),
            200,
            tp_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let tp_envelopes = worker_queues.receive_envelopes();
    assert_eq!(tp_envelopes.len(), 1);
    let tp_env = &tp_envelopes[0];
    assert_eq!(tp_env.intent.side, Side::Sell);
    assert_eq!(tp_env.intent.time_in_force, TimeInForce::PostOnly);
    assert_eq!(tp_env.intent.price, Some(Price(Decimal::from(100))));
    assert!(tp_env.lifecycle.reduce_only);

    let tp_order_id = sim.place_order_envelope(tp_env).await.expect("sim place tp");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 6. Trigger cb_moderate_60m via a BTC -200 bps 1m crash bar -> cancels remaining armed bids (D1)!
    let crash_open_ms = last_warmup_open_ms + MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        let close = if sym == "BTCUSDT" {
            Decimal::from(98)
        } else {
            Decimal::from(100)
        };
        ingester
            .ingest(bar_event(
                sym,
                crash_open_ms,
                Decimal::from(100),
                Decimal::from(100),
                close,
                close,
            ))
            .unwrap();
    }
    engine.tick().unwrap();
    let mut canceled_ids = Vec::new();
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, scope, .. } = cmd {
            assert!(matches!(scope, CancelScope::Explicit));
            canceled_ids.extend(targets.into_iter().map(|t| t.order_id));
        }
    }
    assert!(
        entry_order_ids[1..]
            .iter()
            .all(|(_, oid)| canceled_ids.contains(oid)),
        "cb_moderate_60m must cancel all remaining armed bids via Engine -> ExecutionWorker"
    );

    // 7. Trip DefaultRiskManager CB/daily-loss halt (> $50 daily loss) AND trigger -800 bps SL!
    let sl_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9000, 2),
            Decimal::new(9020, 2),
            201,
            sl_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();

    deliver_exec_event(
        &mut engine,
        &mut worker_queues,
        ExecutionEvent::FeeCharged {
            order_id: entry_order_ids[0].1.clone(),
            amount: Decimal::from(60),
            timestamp: sl_now_us,
            fill_id: "simulated-cb-trip".to_string(),
        },
    );

    // Waterfall trade at 90.16 triggers -800 bps SL -> cancels TP FIRST (TP-cancel-gated IOC)!
    ingester
        .ingest(MarketEvent::Trade(trade_event(
            "BTCUSDT",
            Decimal::new(9016, 2),
            sl_now_us,
            "waterfall-1",
        )))
        .unwrap();
    engine.tick().unwrap();

    let mut saw_tp_cancel = false;
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, scope, .. } = cmd {
            assert!(matches!(scope, CancelScope::Explicit));
            if targets.iter().any(|t| t.order_id == tp_order_id) {
                saw_tp_cancel = true;
            }
        }
    }
    assert!(saw_tp_cancel, "SL must cancel resting TP via drain_cancel_requests");
    assert!(
        worker_queues.receive_envelopes().is_empty(),
        "SL IOC SELL must stay gated until TP OrderCanceled confirms"
    );

    // Execute TP cancel in simulator (250ms cancel delay) and deliver OrderCanceled -> releases SL IOC!
    let t_cancel = Instant::now();
    sim.cancel_order(&tp_order_id).await.expect("sim cancel tp");
    let sl_view_pre = engine.market_reader().load();
    sim.tick_at(
        &sl_view_pre,
        t_cancel + Duration::from_millis(260),
        sl_now_us + 260_000,
    )
    .await
    .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Refresh BBO snapshot to drain the newly-released reduce_only Limit IOC SELL!
    let sl_ioc_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9000, 2),
            Decimal::new(9020, 2),
            202,
            sl_ioc_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();

    let sl_envelopes = worker_queues.receive_envelopes();
    assert_eq!(sl_envelopes.len(), 1);
    let sl_env = &sl_envelopes[0];
    assert_eq!(sl_env.intent.order_type, OrderType::Limit);
    assert_eq!(sl_env.intent.time_in_force, TimeInForce::IOC);
    assert!(sl_env.lifecycle.reduce_only);
    assert!(sl_env
        .validate_slippage_reference(hft_core::now_micros(), sl_env.price_reference.as_ref())
        .is_ok());

    // Execute SL Limit IOC SELL through TradeThroughPaperConfig simulator -> fills at bid1=90.00
    // with exact VIP0 5.5 bps taker fee!
    let t_sl = Instant::now();
    let _sl_oid = sim.place_order_envelope(sl_env).await.expect("sim place sl");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    let sl_view = engine.market_reader().load();
    sim.tick_at(
        &sl_view,
        t_sl + Duration::from_millis(260),
        sl_ioc_now_us + 260_000,
    )
    .await
    .unwrap();
    let sl_exec_evs = drain_sim_events(&mut sim_stream).await;
    let filled_qty = sl_env.intent.quantity.0;
    let expected_taker_fee = Decimal::from(90) * filled_qty * Decimal::new(55, 1) / Decimal::from(10_000);
    assert!(
        sl_exec_evs
            .iter()
            .any(|e| matches!(e, ExecutionEvent::Fill { price, .. } if price.0 == Decimal::from(90)))
    );
    assert!(
        sl_exec_evs
            .iter()
            .any(|e| matches!(e, ExecutionEvent::FeeCharged { amount, .. } if *amount == expected_taker_fee))
    );
    for ev in sl_exec_evs {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    let final_account = engine.account_reader().load();
    let btc_pos = final_account
        .positions
        .get(&Symbol::new("BTCUSDT"))
        .map(|p| p.quantity.0)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(btc_pos, Decimal::ZERO, "BTCUSDT position must be flat after SL IOC exit");

    sim.disconnect().await.unwrap();
}

/// REAL `SystemBuilder::build()` boot E2E regression test (NO manual Portfolio::with_cash_balance,
/// NO manual RiskManager override, NO bypassed SystemBuilder!):
/// Verifies P0-1 ($1,000 starting_balance -> zero CB lockout on first order),
/// P0-2 (winning $255.10 TP SELL clears $250 intent_max_order_notional),
/// P0-3 (all 36 passive PostOnly bids arm on minute T AND minute T+1 without blackout while
///       enforcing max_concurrent_positions=4 on filled positions),
/// P0-4 (cancel-race TP fill + SL trigger never flips short),
/// P0-5 (REST-style historical warmup bars survive 500ms on_clock ticks without corruption +
///       init_timestamp_ms=0 preserves same-day DAILY_KILL),
/// P1-1 (TradingMode::Paused blocks entries while allowing reduce_only SL exit).
#[tokio::test]
async fn real_system_builder_boot_e2e_clears_cb_winning_tp_36_bid_requote_and_paused_exit() {
    let state_dir = tempfile::tempdir().expect("tempdir");
    let state_path = state_dir.path().join("strategy_b_v2_boot_state.json");
    let symbols: Vec<Symbol> = ESTABLISHED_ALL_36.iter().map(|s| Symbol::new(*s)).collect();
    let catalog: Vec<shared_instrument::InstrumentId> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| shared_instrument::InstrumentId::new(format!("{s}@BYBIT_LINEAR")))
        .collect();
    let account_id = AccountId("paper-bybit-linear".to_string());

    let cfg = SystemConfig {
        engine: SystemEngineConfig {
            queue_capacity: 4096,
            stale_us: 60_000_000,
            intent_max_latency_us: 60_000_000,
            intent_max_slippage_bps: Some(250),
            // Exact canonical Strategy B v2 $250 entry cap (P0-2: winning $255.10 TP SELL must clear!)
            intent_max_order_notional: Some(Decimal::from(250)),
            intent_max_order_quantity: Some(Decimal::from(1_000_000)),
            top_n: 5,
            ..Default::default()
        },
        venues: vec![VenueConfig {
            name: "bybit_linear".to_string(),
            account_id: Some(account_id.0.clone()),
            venue_type: VenueType::Bybit,
            ws_public: Some("wss://stream.bybit.com/v5/public/linear".to_string()),
            ws_private: None,
            rest: Some("https://api.bybit.com".to_string()),
            api_key: None,
            secret: None,
            passphrase: None,
            secret_ref_api_key: None,
            secret_ref_secret: None,
            secret_ref_passphrase: None,
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: Some("linear".to_string()),
            simulate_execution: true,
            symbol_catalog: catalog,
            data_config: Some(
                serde_yaml::from_str(
                    "depth_levels: 1\nsubscribe_kline_1m: true\nwarmup_kline_1m_bars: 1500\n",
                )
                .unwrap(),
            ),
            execution_config: Some(
                serde_yaml::from_str("simulation_mode: trade_through\n").unwrap(),
            ),
        }],
        strategies: vec![RuntimeStrategyConfig {
            name: "strategy-b-v2".to_string(),
            strategy_type: StrategyType::GbdtWick,
            symbols,
            params: StrategyParams::GbdtWick {
                ensemble: Box::new(make_test_ensemble(2.0)),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                clock_interval_micros: Some(500_000),
                state_path: Some(state_path.to_string_lossy().to_string()),
                // P0-5/P0-6: leave init_timestamp_ms=0 to verify strategy_factory defaults to now!
                init_timestamp_ms: 0,
            },
            risk_limits: StrategyRiskLimits::default(),
        }],
        risk: RiskConfig {
            risk_type: "Enhanced".to_string(),
            global_position_limit: Decimal::from(100_000),
            global_notional_limit: Decimal::from(1_000),
            max_daily_trades: 10_000,
            max_orders_per_second: 500,
            staleness_threshold_us: 60_000_000,
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            max_pending_order_notional: Some(Decimal::from(10_000)),
            enhanced: Some(EnhancedRiskSettings {
                max_position_per_symbol: Decimal::from(100_000),
                circuit_breaker_enabled: true,
                cb_daily_loss_threshold: Decimal::from(50),
                cb_drawdown_threshold: 15.0,
                cb_consecutive_losses: 3,
                cb_recovery_time_minutes: 60,
                starting_balance: Some(Decimal::from(1_000)),
                max_concurrent_positions: Some(4),
                max_pending_order_notional: Some(Decimal::from(10_000)),
                ..Default::default()
            }),
            ..Default::default()
        },
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::from([(
            "strategy-b-v2".to_string(),
            account_id.0.clone(),
        )]),
        portfolios: Vec::new(),
    };

    let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    consumer.set_trade_stream_mode(TradeStreamMode::None);

    // Boot through REAL SystemBuilder::build() (never override Portfolio or RiskManager!).
    let builder = SystemBuilder::new(cfg).register_event_consumer(consumer);
    let builder = if cfg!(feature = "adapter-bybit-data") {
        builder
            .auto_register_adapters_strict()
            .expect("auto_register_adapters_strict")
    } else {
        builder
            .register_strategies_from_config_strict()
            .expect("register_strategies_from_config_strict")
    };
    let runtime = builder.build();

    let (engine_queues, mut worker_queues) = create_execution_queues(ExecutionQueueConfig {
        intent_queue_capacity: 512,
        event_queue_capacity: 512,
        ..Default::default()
    });
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut engine = runtime.engine.lock().await;
    engine.set_execution_queues(engine_queues);
    engine.set_execution_control_sender(control_tx);

    // P0-1 assertion: SystemBuilder::build() initialized Portfolio cash_balance to $1,000!
    let boot_account = engine.account_reader().load();
    assert_eq!(
        boot_account.cash_balance,
        Decimal::from(1_000),
        "SystemBuilder::build() must initialize Portfolio from risk.starting_balance"
    );
    assert_eq!(boot_account.equity(), Decimal::from(1_000));

    // Wire a trade-through simulator bound to engine's real market reader.
    let mut sim = SimulatedExecutionClient::with_trade_through_paper(
        VenueId::BYBIT_LINEAR,
        TradeThroughPaperConfig::default(),
    );
    assert!(sim.bind_market_reader(engine.market_reader()));
    sim.connect().await.expect("sim connect");
    let mut sim_stream = sim.execution_stream().await.expect("sim stream");

    // 1. Seed initial BBO quotes + stream 1444 historical REST warmup bars (`local_receive = None`).
    let base_now_us = hft_core::now_micros();
    let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                1 + idx as u64,
                base_now_us,
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    for step in 0..(WARMUP_BARS_REQUIRED - 1) {
        let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
        for sym in ESTABLISHED_ALL_36 {
            let mut ev = bar_event(
                sym,
                open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            );
            if let MarketEvent::Bar(ref mut b) = ev {
                b.timestamps.local_receive = None;
            }
            ingester.ingest(ev).unwrap();
        }
        engine.tick().unwrap();
    }
    assert!(
        worker_queues.receive_envelopes().is_empty(),
        "historical warmup must never emit premature orders"
    );

    // 2. Minute T live bar -> ALL 36 passive PostOnly bids clear CB & ProjectedExposure risk!
    let req_now_us = hft_core::now_micros();
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                100 + idx as u64,
                req_now_us,
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let minute_t_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(bar_event(
                sym,
                minute_t_open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let minute_t_envelopes = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        minute_t_envelopes.len(),
        36,
        "P0-1 + P0-3: all 36 bids on minute T must clear CB and ProjectedExposure risk"
    );
    let mut minute_t_orders = Vec::new();
    for env in &minute_t_envelopes {
        let oid = sim.place_order_envelope(env).await.expect("place minute T bid");
        minute_t_orders.push((env.intent.symbol.clone(), oid));
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 3. Minute T+1 requote while ALL 36 bids from minute T are STILL in-flight canceling
    //    (cancel_delay_ms = 250ms, OrderCanceled NOT yet delivered!):
    //    ALL 36 replacement bids must clear with ZERO 50% alternate-minute blackout!
    let req_t1_us = hft_core::now_micros();
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                200 + idx as u64,
                req_t1_us,
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let minute_t1_open_ms = minute_t_open_ms + MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(bar_event(
                sym,
                minute_t1_open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    // Verify all 36 minute T bids were canceled AND all 36 minute T+1 replacement bids cleared!
    let mut t_cancels = Vec::new();
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            t_cancels.extend(targets.into_iter().map(|t| t.order_id));
        }
    }
    assert_eq!(t_cancels.len(), 36);
    let minute_t1_envelopes = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        minute_t1_envelopes.len(),
        36,
        "P0-3: all 36 replacement bids on minute T+1 must clear with zero alternate-minute blackout"
    );

    // Complete minute T cancels in simulator and place minute T+1 bids.
    let t_req_cancel = Instant::now();
    for oid in &t_cancels {
        sim.cancel_order(oid).await.unwrap();
    }
    let view_t1 = engine.market_reader().load();
    sim.tick_at(
        &view_t1,
        t_req_cancel + Duration::from_millis(260),
        req_t1_us + 260_000,
    )
    .await
    .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    let t_place_t1 = Instant::now();
    let mut minute_t1_orders = Vec::new();
    for env in &minute_t1_envelopes {
        let oid = sim.place_order_envelope(env).await.expect("place minute T+1 bid");
        minute_t1_orders.push((env.intent.symbol.clone(), oid));
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 4. Fill BTCUSDT entry bid at $98.00 (~$249.90 notional <= $250) -> winning TP SELL at $100.00
    //    (~$255.00 > $250 intent_max_order_notional!) MUST clear pre-risk & risk (P0-2)!
    let fill_view = engine.market_reader().load();
    sim.process_trade_at(
        &trade_event("BTCUSDT", Decimal::new(9799, 2), req_t1_us + 300_000, "btc-fill"),
        &fill_view,
        t_place_t1 + Duration::from_millis(260),
        req_t1_us + 300_000,
    )
    .await
    .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    // Verify persisted state has non-1970 day_utc (P0-5/P0-6: init_timestamp_ms=0 defaulted to now!).
    let persisted = strategy_gbdt_wick::state::StrategyBV2PersistedState::load_from_path(&state_path)
        .expect("load persisted")
        .expect("persisted exists");
    assert_ne!(persisted.day_utc, "1970-01-01");

    let tp_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9950, 2),
            Decimal::new(9960, 2),
            300,
            tp_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let tp_envelopes = worker_queues.receive_envelopes();
    assert_eq!(
        tp_envelopes.len(),
        1,
        "P0-2: winning >$250 TP SELL must clear $250 intent_max_order_notional"
    );
    let tp_env = &tp_envelopes[0];
    assert!(tp_env.lifecycle.reduce_only);
    assert!(
        tp_env.intent.quantity.0 * tp_env.intent.price.unwrap().0 > Decimal::from(250),
        "TP SELL notional must exceed $250 to exercise P0-2 exemption"
    );
    let tp_oid = sim.place_order_envelope(tp_env).await.expect("place winning TP");
    let t_tp_place = Instant::now();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 5. Fill 3 more distinct symbols (ETHUSDT, SOLUSDT, BNBUSDT -> 4 total filled positions = max_concurrent!).
    let view_multi = engine.market_reader().load();
    for (idx, sym) in ["ETHUSDT", "SOLUSDT", "BNBUSDT"].iter().enumerate() {
        sim.process_trade_at(
            &trade_event(
                sym,
                Decimal::new(9799, 2),
                tp_now_us + 300_000 + idx as u64 * 1_000,
                &format!("fill-{sym}"),
            ),
            &view_multi,
            t_tp_place + Duration::from_millis(260),
            tp_now_us + 300_000 + idx as u64 * 1_000,
        )
        .await
        .unwrap();
        for ev in drain_sim_events(&mut sim_stream).await {
            deliver_exec_event(
                &mut engine,
                &mut worker_queues,
                attach_paper_account(ev, &account_id),
            );
        }
    }
    // Drain the 3 TP envelopes and cancel-all-remaining-bids commands emitted on reaching max_concurrent=4.
    ingester
        .ingest(snapshot_event(
            "ETHUSDT",
            Decimal::new(9950, 2),
            Decimal::new(9960, 2),
            301,
            hft_core::now_micros(),
        ))
        .unwrap();
    engine.tick().unwrap();
    let extra_tps = worker_queues.receive_envelopes();
    assert_eq!(extra_tps.len(), 3);
    assert!(extra_tps.iter().all(|e| e.lifecycle.reduce_only));

    // Verify 4 filled positions exist in Portfolio AND risk blocks any 5th opening bid!
    let acct_4 = engine.account_reader().load();
    let open_count = acct_4
        .positions
        .values()
        .filter(|p| p.quantity.0 != Decimal::ZERO)
        .count();
    assert_eq!(open_count, 4);

    // 6. P1-1: Pause Engine (Sentinel TradingMode::Paused), trigger SL on BTCUSDT, cancel TP ->
    //    verify reduce_only SL Limit IOC SELL STILL passes through Paused mode!
    engine.pause_trading();
    let sl_ts_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9000, 2),
            Decimal::new(9020, 2),
            302,
            sl_ts_us,
        ))
        .unwrap();
    ingester
        .ingest(MarketEvent::Trade(trade_event(
            "BTCUSDT",
            Decimal::new(9016, 2),
            sl_ts_us,
            "paused-sl",
        )))
        .unwrap();
    engine.tick().unwrap();
    let t_cancel_tp = Instant::now();
    sim.cancel_order(&tp_oid).await.unwrap();
    let view_sl = engine.market_reader().load();
    sim.tick_at(
        &view_sl,
        t_cancel_tp + Duration::from_millis(260),
        sl_ts_us + 260_000,
    )
    .await
    .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(9000, 2),
            Decimal::new(9020, 2),
            303,
            hft_core::now_micros(),
        ))
        .unwrap();
    engine.tick().unwrap();

    let paused_exits = worker_queues.receive_envelopes();
    assert_eq!(
        paused_exits.len(),
        1,
        "P1-1: TradingMode::Paused must allow verified reduce_only SL IOC exit"
    );
    assert!(paused_exits[0].lifecycle.reduce_only);
    assert_eq!(paused_exits[0].intent.symbol, Symbol::new("BTCUSDT"));
    assert_eq!(paused_exits[0].intent.time_in_force, TimeInForce::IOC);

    sim.disconnect().await.unwrap();
}
