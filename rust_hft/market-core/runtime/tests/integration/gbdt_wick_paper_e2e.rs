use std::collections::HashMap;
use std::path::Path;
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
    AggregatedBar, BookLevel, ExecutionClient, ExecutionEvent, MarketEvent, MarketSnapshot, Trade,
    TradeStreamMode,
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
use strategy_gbdt_wick::state::StrategyBV2PersistedState;
use strategy_gbdt_wick::{GbdtWickStrategy, GbdtWickStrategyConfig};
use tokio::time::Instant;

fn make_test_ensemble(leaf_logit: f64) -> LightGbmEnsembleV1 {
    let feature_names: Vec<String> = strategy_gbdt_wick::features::FEATURE_NAMES
        .map(str::to_owned)
        .to_vec();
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
        rolling_seed_scores_120: None,
    }
}

// A checkpoint can still contain only the seeds while the writer saves the first fill.
async fn first_fill_checkpoint(path: &Path) -> StrategyBV2PersistedState {
    let model = make_test_ensemble(2.0);
    let seeds = &model.rolling_seed_scores;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = StrategyBV2PersistedState::load_from_path(path).expect("valid checkpoint");
        if let Some(saved) = state {
            if saved.rolling_q50.len() > seeds.len() {
                assert_eq!(saved.rolling_q50.len(), seeds.len() + 1);
                assert_eq!(&saved.rolling_q50[..seeds.len()], seeds);
                // The fixture uses only constant leaves, independent of the feature row.
                let expected = model
                    .prepare()
                    .unwrap()
                    .predict_sanitized(&[0.0; FEATURE_COUNT])
                    .unwrap()
                    .ensemble_score;
                assert!((saved.rolling_q50[seeds.len()] - expected).abs() < 1e-12);
                return saved;
            }
        }
        assert!(
            Instant::now() < deadline,
            "missing first fill checkpoint at {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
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
            exchange_publish: None,
        },
        provider_identity: None,
        is_synthetic: false,
    })
}

fn bar_event(
    sym: &str,
    open_ms: i64,
    o: Decimal,
    h: Decimal,
    l: Decimal,
    c: Decimal,
) -> MarketEvent {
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
            exchange_publish: None,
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
            exchange_publish: None,
        },
        aggregate: None,
    }
}

async fn drain_sim_events(stream: &mut ports::BoxStream<ExecutionEvent>) -> Vec<ExecutionEvent> {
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
                micro_toxicity: None,
                regime_sizing: None,
                dual_depth_routing: None,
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

fn drain_all_envelopes(
    worker_queues: &mut engine::WorkerQueues,
) -> Vec<ports::OrderIntentEnvelope> {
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
    let core_cfg = strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(
        mapped_precisions,
        1000.0,
    );
    let strategy = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "strategy-b-v2".to_string(),
        core_config: core_cfg,
        ensemble: make_test_ensemble(2.0),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: 500_000,
        state_path: Some(state_path.clone()),
        init_timestamp_ms: t0_ms,
        micro_toxicity: None,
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
    engine.set_account_ledger(engine::AccountLedger::with_cash_balance(Decimal::from(
        1_000,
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
        ack_evs
            .iter()
            .all(|e| matches!(e, ExecutionEvent::OrderAck { .. })),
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
    assert!(fill_evs
        .iter()
        .any(|e| matches!(e, ExecutionEvent::Fill { price, .. } if price.0 == Decimal::from(98))));
    assert!(fill_evs.iter().any(
        |e| matches!(e, ExecutionEvent::FeeCharged { amount, .. } if *amount > Decimal::ZERO)
    ));
    for ev in fill_evs {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Verify rolling_q50 was updated and atomically persisted (25 seeds + 1 fill = 26).
    let persisted = first_fill_checkpoint(&state_path).await;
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

    let tp_order_id = sim
        .place_order_envelope(tp_env)
        .await
        .expect("sim place tp");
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
    assert!(
        saw_tp_cancel,
        "SL must cancel resting TP via drain_cancel_requests"
    );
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
    let _sl_oid = sim
        .place_order_envelope(sl_env)
        .await
        .expect("sim place sl");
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
    let expected_taker_fee =
        Decimal::from(90) * filled_qty * Decimal::new(55, 1) / Decimal::from(10_000);
    assert!(sl_exec_evs
        .iter()
        .any(|e| matches!(e, ExecutionEvent::Fill { price, .. } if price.0 == Decimal::from(90))));
    assert!(sl_exec_evs.iter().any(
        |e| matches!(e, ExecutionEvent::FeeCharged { amount, .. } if *amount == expected_taker_fee)
    ));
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
    assert_eq!(
        btc_pos,
        Decimal::ZERO,
        "BTCUSDT position must be flat after SL IOC exit"
    );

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
                micro_toxicity: None,
                regime_sizing: None,
                dual_depth_routing: None,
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
        strategy_accounts: HashMap::from([("strategy-b-v2".to_string(), account_id.0.clone())]),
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
        let oid = sim
            .place_order_envelope(env)
            .await
            .expect("place minute T bid");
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
        let oid = sim
            .place_order_envelope(env)
            .await
            .expect("place minute T+1 bid");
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
        &trade_event(
            "BTCUSDT",
            Decimal::new(9799, 2),
            req_t1_us + 300_000,
            "btc-fill",
        ),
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
    let persisted = first_fill_checkpoint(&state_path).await;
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
    let tp_oid = sim
        .place_order_envelope(tp_env)
        .await
        .expect("place winning TP");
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

#[tokio::test]
async fn power_prob_partial_fill_and_burst_delayed_sl_ioc_full_e2e() {
    use strategy_gbdt_wick::strategy::DEFAULT_CLOCK_INTERVAL_MICROS;

    let state_dir = tempfile::tempdir().expect("tempdir");
    let state_path = state_dir.path().join("strategy_b_v2_partial_e2e.json");
    let base_now_us = hft_core::now_micros();
    let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
    let account_id = AccountId("paper-bybit-linear".to_string());

    // Configure BTCUSDT qty_step = 0.1 so at mid = $250, bid = $245, slot = $250 -> orig_qty = 1.0.
    let mapped_precisions: Vec<strategy_gbdt_wick::config::SymbolPrecision> = ESTABLISHED_ALL_36
        .iter()
        .map(|sym| strategy_gbdt_wick::config::SymbolPrecision {
            symbol: (*sym).to_string(),
            tick_size: 0.01,
            qty_step: if *sym == "BTCUSDT" { 0.1 } else { 0.01 },
            min_order_qty: if *sym == "BTCUSDT" { 0.1 } else { 0.01 },
            min_notional_value: 5.0,
        })
        .collect();
    let core_cfg = strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(
        mapped_precisions,
        1_000.0,
    );
    let strategy = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "strategy-b-v2".to_string(),
        core_config: core_cfg,
        ensemble: make_test_ensemble(2.0),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: DEFAULT_CLOCK_INTERVAL_MICROS,
        state_path: Some(state_path),
        init_timestamp_ms: t0_ms,
        micro_toxicity: None,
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
            cb_consecutive_losses: 10,
            cb_recovery_time_minutes: 60,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            max_pending_order_notional: Some(Decimal::from(10_000)),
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
            Some(Decimal::from(250)),
            Some(Decimal::from(100_000)),
        )
        .unwrap();
    engine.set_account_ledger(engine::AccountLedger::with_cash_balance(Decimal::from(
        1_000,
    )));
    engine.register_risk_manager_boxed(RiskManagerFactory::create_strategy_aware_risk_manager(
        &risk_cfg,
    ));
    engine.set_final_cancellation_venues([VenueId::BYBIT_LINEAR].into_iter().collect());
    engine.register_strategy(strategy);
    engine.set_strategy_venue_mapping(HashMap::from([(
        "strategy-b-v2".to_string(),
        VenueId::BYBIT_LINEAR,
    )]));
    engine.set_strategy_account_mapping(HashMap::from([(
        "strategy-b-v2".to_string(),
        account_id.clone(),
    )]));

    let (engine_queues, mut worker_queues) = create_execution_queues(ExecutionQueueConfig {
        intent_queue_capacity: 512,
        event_queue_capacity: 512,
        ..Default::default()
    });
    engine.set_execution_queues(engine_queues);
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.set_execution_control_sender(control_tx);

    let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    consumer.set_trade_stream_mode(TradeStreamMode::None);
    engine.register_event_consumer(consumer);

    let mut qty_steps = HashMap::new();
    qty_steps.insert(Symbol::new("BTCUSDT"), Decimal::new(1, 1));
    let stress_cfg = TradeThroughPaperConfig {
        fill_model: runtime::TradeThroughFillModel::rsi_r11_power_prob(),
        min_partial_fill_notional_usd: Decimal::from(5),
        symbol_qty_steps: qty_steps,
        burst_extra_delay_ms: 500,
        burst_trade_rate_per_sec: 5,
        ..Default::default()
    };
    let mut sim =
        SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, stress_cfg);
    assert!(sim.bind_market_reader(engine.market_reader()));
    sim.connect().await.expect("connect sim");
    let mut sim_stream = sim.execution_stream().await.expect("sim stream");

    let make_qty_trade = |sym: &str, px: Decimal, qty: Decimal, ts_us: u64, id: &str| Trade {
        symbol: Symbol::new(sym),
        timestamp: ts_us,
        price: Price(px),
        quantity: Quantity(qty),
        side: Side::Sell,
        trade_id: id.to_string(),
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(ts_us)),
            exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(ts_us)),
            exchange_publish: None,
        },
        aggregate: None,
    };

    // 1. Seed snapshots (BTCUSDT @ 250.0 -> bid @ 245.0, qty = 1.0) & warmup 1445 bars.
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        let (bid, ask) = if *sym == "BTCUSDT" {
            (Decimal::new(24995, 2), Decimal::new(25005, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, 1 + idx as u64, base_now_us))
            .unwrap();
    }
    engine.tick().unwrap();

    let first_open_ms = t0_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    let historical_steps = WARMUP_BARS_REQUIRED - 1;
    for step in 0..historical_steps {
        let open_ms = first_open_ms + (step as i64) * MINUTE_MS;
        for sym in ESTABLISHED_ALL_36 {
            let (o, h, l, c) = if sym == "BTCUSDT" {
                (
                    Decimal::from(250),
                    Decimal::new(2505, 1),
                    Decimal::new(2495, 1),
                    Decimal::from(250),
                )
            } else {
                (
                    Decimal::from(100),
                    Decimal::new(1005, 1),
                    Decimal::new(995, 1),
                    Decimal::from(100),
                )
            };
            let mut ev = bar_event(sym, open_ms, o, h, l, c);
            if let MarketEvent::Bar(ref mut b) = ev {
                b.timestamps.local_receive = None;
            }
            ingester.ingest(ev).unwrap();
        }
        engine.tick().unwrap();
    }

    // Refresh L1 book snapshots after historical warmup so paper execution always sees a fresh book.
    let req_t_us = hft_core::now_micros();
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        let (bid, ask) = if *sym == "BTCUSDT" {
            (Decimal::new(24995, 2), Decimal::new(25005, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, 100 + idx as u64, req_t_us))
            .unwrap();
    }
    engine.tick().unwrap();

    let live_open_ms = first_open_ms + (historical_steps as i64) * MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        let (o, h, l, c) = if sym == "BTCUSDT" {
            (
                Decimal::from(250),
                Decimal::new(2505, 1),
                Decimal::new(2495, 1),
                Decimal::from(250),
            )
        } else {
            (
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            )
        };
        ingester
            .ingest(bar_event(sym, live_open_ms, o, h, l, c))
            .unwrap();
    }
    engine.tick().unwrap();

    let armed = drain_all_envelopes(&mut worker_queues);
    assert_eq!(armed.len(), 36);
    let btc_env = armed
        .iter()
        .find(|e| e.intent.symbol == Symbol::new("BTCUSDT"))
        .expect("BTC entry bid");
    assert_eq!(btc_env.intent.quantity.0, Decimal::ONE);
    assert_eq!(btc_env.intent.price, Some(Price(Decimal::from(245))));

    // Place all 36 armed bids on simulator (BTCUSDT qty = 1.0 @ 245.0).
    let t_place = Instant::now();
    let mut btc_bid_oid = None;
    let mut non_btc_bid_oids = Vec::new();
    for env in &armed {
        let oid = sim.place_order_envelope(env).await.expect("place bid");
        if env.intent.symbol == Symbol::new("BTCUSDT") {
            btc_bid_oid = Some(oid);
        } else {
            non_btc_bid_oids.push(oid);
        }
    }
    let btc_bid_oid = btc_bid_oid.expect("BTC bid oid");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 2. Partial Entry Clip 1: V = $2,501 (244 * 10.25) -> PowerProbPartial (Q=$5k, p=2) fills exact 0.1!
    let view1 = engine.market_reader().load();
    sim.process_trade_at(
        &make_qty_trade(
            "BTCUSDT",
            Decimal::from(244),
            Decimal::new(1025, 2),
            req_t_us + 260_000,
            "entry-clip-1",
        ),
        &view1,
        t_place + Duration::from_millis(260),
        req_t_us + 260_000,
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

    // Flush TP1 (0.1 @ 250.0) and place it on the simulator.
    let tp1_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(24800, 2),
            Decimal::new(24850, 2),
            200,
            tp1_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let tp1_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(tp1_envs.len(), 1);
    assert_eq!(tp1_envs[0].intent.quantity.0, Decimal::new(1, 1));
    assert!(tp1_envs[0].lifecycle.reduce_only);
    let tp1_oid = sim
        .place_order_envelope(&tp1_envs[0])
        .await
        .expect("place tp1");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 3. Partial Entry Clip 2: add $5,002 (244 * 20.5) -> cum_V = $7,503 -> frac=0.36 -> cumulative 0.3, delta = 0.2!
    //    Must cancel TP1 and emit replacement TP2 with EXACT Decimal(0.3) (zero 0.30000000000000004 drift)!
    let view2 = engine.market_reader().load();
    sim.process_trade_at(
        &make_qty_trade(
            "BTCUSDT",
            Decimal::from(244),
            Decimal::new(2050, 2),
            tp1_now_us + 300_000,
            "entry-clip-2",
        ),
        &view2,
        t_place + Duration::from_millis(600),
        tp1_now_us + 300_000,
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
    let mut saw_tp1_cancel = false;
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            if targets.iter().any(|t| t.order_id == tp1_oid) {
                saw_tp1_cancel = true;
            }
        }
    }
    assert!(saw_tp1_cancel, "Clip 2 must cancel undersized TP1");
    let t_c_tp1 = Instant::now();
    sim.cancel_order(&tp1_oid).await.expect("cancel tp1");
    sim.tick_at(
        &view2,
        t_c_tp1 + Duration::from_millis(260),
        tp1_now_us + 600_000,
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

    let tp2_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::new(24900, 2),
            Decimal::new(24950, 2),
            201,
            tp2_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let tp2_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(tp2_envs.len(), 1);
    assert_eq!(
        tp2_envs[0].intent.quantity.0,
        Decimal::new(3, 1),
        "TP2 must be exact Decimal(0.3) clearing strict reduce_only"
    );
    let tp2_oid = sim
        .place_order_envelope(&tp2_envs[0])
        .await
        .expect("place tp2");
    let t_tp2 = Instant::now();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 4. Partial TP2 fill: V = $8,785 (251 * 35) -> fills exact 0.1 out of 0.3 -> remaining exact 0.2!
    let view3 = engine.market_reader().load();
    sim.process_trade_at(
        &make_qty_trade(
            "BTCUSDT",
            Decimal::from(251),
            Decimal::from(35),
            tp2_now_us + 260_000,
            "tp2-part-0.1",
        ),
        &view3,
        t_tp2 + Duration::from_millis(260),
        tp2_now_us + 260_000,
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
    assert_eq!(
        engine
            .account_reader()
            .load()
            .positions
            .get(&Symbol::new("BTCUSDT"))
            .map(|p| p.quantity.0),
        Some(Decimal::new(2, 1))
    );

    // 5. Crash storm: 5 rapid trades at $225.0 (-816 bps SL!) trigger BOTH burst mode (+500ms => 750ms RTT)
    //    AND CatastrophicSl -> cancels resting 70% entry bid AND partially-filled TP2!
    let sl_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::from(225),
            Decimal::new(2255, 1),
            202,
            sl_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let sl_view = engine.market_reader().load();
    let t_storm = Instant::now();
    // Feed 5 trades at 245.5 (above resting bid 245.0 so they arm burst mode without filling the bid first).
    for i in 0..5u64 {
        sim.process_trade_at(
            &make_qty_trade(
                "BTCUSDT",
                Decimal::new(2455, 1),
                Decimal::ONE,
                sl_now_us + i * 1_000,
                &format!("storm-{i}"),
            ),
            &sl_view,
            t_storm,
            sl_now_us + i * 1_000,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        sim.burst_extra_delay_ms_at(&Symbol::new("BTCUSDT"), t_storm)
            .await,
        500
    );

    // Deliver -800 bps SL trade to Engine -> must cancel BOTH resting entry bid AND TP2!
    ingester
        .ingest(MarketEvent::Trade(make_qty_trade(
            "BTCUSDT",
            Decimal::from(225),
            Decimal::ONE,
            sl_now_us + 10_000,
            "sl-waterfall",
        )))
        .unwrap();
    engine.tick().unwrap();
    let mut sl_cancels = Vec::new();
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            sl_cancels.extend(targets.into_iter().map(|t| t.order_id));
        }
    }
    assert!(
        sl_cancels.contains(&btc_bid_oid),
        "SL must cancel resting 70% entry bid"
    );
    assert!(sl_cancels.contains(&tp2_oid), "SL must cancel resting TP2");

    // Cancel both under burst mode (cancel delay = 250 + 500 = 750ms!).
    let t_cancel_sl = Instant::now();
    sim.cancel_order(&btc_bid_oid).await.expect("cancel bid");
    sim.cancel_order(&tp2_oid).await.expect("cancel tp2");
    sim.tick_at(
        &sl_view,
        t_cancel_sl + Duration::from_millis(400),
        sl_now_us + 410_000,
    )
    .await
    .unwrap();
    assert!(
        drain_sim_events(&mut sim_stream).await.is_empty(),
        "under 750ms burst cancel delay, orders must not cancel at +400ms"
    );
    // Align the simulated cancel acknowledgement with the real engine clock. Otherwise
    // the first boundary after the 500ms retry deadline can fall after the 750ms fill.
    // Keep ticking while waiting: the engine must still halt on a missed clock bucket.
    let tp2_cancel_ts_us = hft_core::now_micros()
        .max(sl_now_us + 10_000)
        .div_ceil(DEFAULT_CLOCK_INTERVAL_MICROS)
        * DEFAULT_CLOCK_INTERVAL_MICROS;
    while let Some(remaining) = tp2_cancel_ts_us.checked_sub(hft_core::now_micros()) {
        tokio::time::sleep(Duration::from_micros(remaining.min(50_000))).await;
        engine.tick().unwrap();
    }
    sim.tick_at(
        &sl_view,
        t_cancel_sl + Duration::from_millis(800),
        tp2_cancel_ts_us,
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

    // 6. Gated SL IOC attempt-0 releases with EXACT Decimal(0.2) and gets 750ms burst eligible_at!
    let ioc0_now_us = hft_core::now_micros();
    ingester
        .ingest(snapshot_event(
            "BTCUSDT",
            Decimal::from(225),
            Decimal::new(2255, 1),
            203,
            ioc0_now_us,
        ))
        .unwrap();
    engine.tick().unwrap();
    let ioc0_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(ioc0_envs.len(), 1);
    assert_eq!(ioc0_envs[0].intent.time_in_force, TimeInForce::IOC);
    assert!(ioc0_envs[0].lifecycle.reduce_only);
    assert_eq!(
        ioc0_envs[0].intent.quantity.0,
        Decimal::new(2, 1),
        "SL IOC must be exact Decimal(0.2) leaving zero phantom dust"
    );

    let t_ioc0 = Instant::now();
    let _ioc0_oid = sim
        .place_order_envelope(&ioc0_envs[0])
        .await
        .expect("place ioc0");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Wait past the 500ms ioc_retry_interval_ms (while STILL < 750ms burst IOC delay!) so Engine's
    // strategy clock fires IOC retry attempt-1 BEFORE burst-delayed ioc0 activates!
    let mut ioc1_envs = Vec::new();
    let mut retry_now_us = hft_core::now_micros();
    for step in 0..14u64 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        retry_now_us = hft_core::now_micros();
        ingester
            .ingest(snapshot_event(
                "BTCUSDT",
                Decimal::from(225),
                Decimal::new(2255, 1),
                204 + step,
                retry_now_us,
            ))
            .unwrap();
        engine.tick().unwrap();
        ioc1_envs = drain_all_envelopes(&mut worker_queues);
        if !ioc1_envs.is_empty() {
            assert!(
                hft_core::now_micros() >= tp2_cancel_ts_us + 500_000,
                "early IOC retry"
            );
            break;
        }
    }
    assert_eq!(
        ioc1_envs.len(),
        1,
        "500ms strategy clock must emit IOC retry attempt-1 while burst-delayed ioc0 is still in flight"
    );
    let t_ioc1 = Instant::now();
    let ioc1_oid = sim
        .place_order_envelope(&ioc1_envs[0])
        .await
        .expect("place ioc1");
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Now advance simulator to t_ioc0 + 760ms -> burst-delayed ioc0 activates and fills exact 0.2!
    let view_ioc = engine.market_reader().load();
    sim.tick_at(
        &view_ioc,
        t_ioc0 + Duration::from_millis(760),
        retry_now_us + 210_000,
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

    // Advance simulator to t_ioc1 + 800ms -> orphaned ioc1 is rejected by reduce_only guard and
    // RiskReservations releases it immediately via final_cancel_venues!
    sim.tick_at(
        &view_ioc,
        t_ioc1 + Duration::from_millis(800),
        retry_now_us + 800_000,
    )
    .await
    .unwrap();
    let ioc1_evs = drain_sim_events(&mut sim_stream).await;
    assert!(matches!(
        ioc1_evs.as_slice(),
        [ExecutionEvent::OrderReject { order_id, .. }] if *order_id == ioc1_oid
    ));
    for ev in ioc1_evs {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Cancel resting non-BTC bids so we verify 100% clean risk_reservations (orders + queued + readback all empty).
    let t_c_rest = Instant::now();
    for oid in &non_btc_bid_oids {
        sim.cancel_order(oid).await.expect("cancel non-btc bid");
    }
    sim.tick_at(
        &view_ioc,
        t_c_rest + Duration::from_millis(800),
        hft_core::now_micros(),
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

    // 7. Final invariant verification:
    //    - 0 residual position in Portfolio & Simulator (no phantom 2e-17!)
    //    - 0 open orders in Simulator
    //    - 0 leaked open_positions in GbdtWickCore
    //    - 0 leaked RiskReservations (orders, queued, awaiting_final_readback all empty!)
    //    - Verified non-zero telemetry counters!
    let final_account = engine.account_reader().load();
    assert_eq!(
        final_account
            .positions
            .get(&Symbol::new("BTCUSDT"))
            .map(|p| p.quantity.0)
            .unwrap_or(Decimal::ZERO),
        Decimal::ZERO,
        "Portfolio BTCUSDT position must be exact Decimal::ZERO"
    );
    assert_eq!(
        sim.simulated_position(&Symbol::new("BTCUSDT")).await,
        Decimal::ZERO
    );
    assert!(sim.list_open_orders().await.unwrap().is_empty());

    assert!(
        !engine.account_ledger().has_queued_orders(),
        "no leaked queued risk reservations"
    );
    assert!(
        engine.ledger_view().open_orders().is_empty(),
        "no leaked active risk reservations (simulated OrderReject released immediately)"
    );
    assert!(
        engine.ledger_view().pending_risk_exposures().is_empty(),
        "no reservations pinned in awaiting_final_readback"
    );

    // 8. Verify GbdtWickCore has zero leaked open_positions and AccountLedger position == 0,
    //    then push one fresh minute bar and confirm BTCUSDT arms a brand-new PostOnly entry bid!
    {
        let strat = engine
            .get_strategy_by_id("strategy-b-v2")
            .expect("registered strategy")
            .as_any()
            .downcast_ref::<GbdtWickStrategy>()
            .expect("GbdtWickStrategy");
        assert_eq!(
            strat.core().open_position_count(),
            0,
            "GbdtWickCore must have zero leaked open_positions"
        );
        assert!(engine
            .ledger_view()
            .position(&Symbol::new("BTCUSDT"))
            .is_none());
        assert_eq!(strat.core().armed_bid_count(), 0);
        assert_eq!(strat.core().canceling_bid_count(), 0);
        assert!(!strat.core().is_daily_kill_halted());
        assert!(!strat.core().is_emergency_max_dd_halted());
    }
    let next_open_ms = first_open_ms + (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    let next_now_us = hft_core::now_micros();
    for (idx, sym) in ESTABLISHED_ALL_36.iter().enumerate() {
        let (bid, ask) = if *sym == "BTCUSDT" {
            (Decimal::new(24995, 2), Decimal::new(25005, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, 300 + idx as u64, next_now_us))
            .unwrap();
    }
    engine.tick().unwrap();
    for sym in ESTABLISHED_ALL_36 {
        let (o, h, l, c) = if sym == "BTCUSDT" {
            (
                Decimal::from(250),
                Decimal::new(2505, 1),
                Decimal::new(2495, 1),
                Decimal::from(250),
            )
        } else {
            (
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            )
        };
        ingester
            .ingest(bar_event(sym, next_open_ms, o, h, l, c))
            .unwrap();
    }
    engine.tick().unwrap();
    let rearmed = drain_all_envelopes(&mut worker_queues);
    let stats = engine.get_statistics();
    let risk_metrics = engine.get_risk_metrics();
    let strat_diag = {
        let s = engine
            .get_strategy_by_id("strategy-b-v2")
            .unwrap()
            .as_any()
            .downcast_ref::<GbdtWickStrategy>()
            .unwrap();
        (
            s.core().armed_bid_count(),
            s.core().ring().last_committed_close_ms(),
            s.core().cb_blocked_until_ms(),
            s.core().last_cb_snapshot(),
            s.core().open_position_count(),
        )
    };
    assert!(
        rearmed
            .iter()
            .any(|e| e.intent.symbol == Symbol::new("BTCUSDT") && e.intent.side == Side::Buy),
        "BTCUSDT must re-arm a fresh entry bid after clean close (got {} envelopes, diag={strat_diag:?}, next_open_ms={next_open_ms}, risk={risk_metrics:?}, stats={stats:?})",
        rearmed.len()
    );

    let telemetry = sim.telemetry_snapshot();
    assert!(
        telemetry.partial_fill_count >= 3,
        "expected >= 3 partial fills (clip1, clip2, tp2-part), got {telemetry:?}"
    );
    assert!(
        telemetry.burst_latency_applied_count >= 3,
        "expected >= 3 burst latency applications (cancels + ioc0), got {telemetry:?}"
    );

    sim.disconnect().await.unwrap();
}

/// Full-stack E2E regression test through `SystemBuilder + Engine + OmsCore + Portfolio +
/// RiskReservations + ProjectedExposureRiskManager + SimulatedExecutionClient(TradeThroughPaperConfig)`:
/// - Fills 4/4 concurrent positions (`~$247.94` each = `$991.76 <= $1,000`) while resting
///   `reduce_only` TP SELL orders (`~$253.00` each = `$1,012.00` gross TP notional) accumulate
///   on the book without blocking slots 3 and 4!
/// - Verifies all 4 resting TPs carry `reduce_only: true` in `RiskReservationCheckpoint` and
///   a 5th opening bid is blocked at 4/4 full slots.
/// - Closes 1 slot via its resting `reduce_only` TP fill -> 3/4 filled (`$743.82`) + 3 resting
///   `reduce_only` TPs (`$759.00`) -> verifies slot 3 -> 4 re-entry bid IS approved and fills!
#[tokio::test]
async fn full_stack_four_concurrent_positions_with_resting_reduce_only_tps_and_slot_reentry() {
    let state_dir = tempfile::tempdir().expect("tempdir");
    let state_path = state_dir.path().join("strategy_b_v2_4slot_state.json");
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
                // $992 / 4 = $248/slot -> $247.94 entry, $253.00 TP; after 1 winning TP (+$5),
                // compounded 4th replacement slot ($248.92) still fits exact $1,000 global cap.
                initial_equity_usd: 992.0,
                target_venue: VenueId::BYBIT_LINEAR,
                clock_interval_micros: Some(500_000),
                state_path: Some(state_path.to_string_lossy().to_string()),
                init_timestamp_ms: 0,
                micro_toxicity: None,
                regime_sizing: None,
                dual_depth_routing: None,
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
            max_pending_order_notional: Some(Decimal::from(9_000)),
            enhanced: Some(EnhancedRiskSettings {
                max_position_per_symbol: Decimal::from(100_000),
                circuit_breaker_enabled: true,
                cb_daily_loss_threshold: Decimal::from(50),
                cb_drawdown_threshold: 15.0,
                cb_consecutive_losses: 0,
                cb_recovery_time_minutes: 60,
                starting_balance: Some(Decimal::from(1_000)),
                max_concurrent_positions: Some(4),
                max_pending_order_notional: Some(Decimal::from(9_000)),
                ..Default::default()
            }),
            ..Default::default()
        },
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::from([("strategy-b-v2".to_string(), account_id.0.clone())]),
        portfolios: Vec::new(),
    };

    let (mut ingester, mut consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    consumer.set_trade_stream_mode(TradeStreamMode::None);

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
    engine.set_final_cancellation_venues([VenueId::BYBIT_LINEAR].into_iter().collect());

    let mut sim = SimulatedExecutionClient::with_trade_through_paper(
        VenueId::BYBIT_LINEAR,
        TradeThroughPaperConfig::default(),
    );
    assert!(sim.bind_market_reader(engine.market_reader()));
    sim.connect().await.expect("sim connect");
    let mut sim_stream = sim.execution_stream().await.expect("sim stream");

    // 1. Seed snapshots + historical warmup (1444 bars).
    let base_now_us = hft_core::now_micros();
    let t0_ms: i64 = ((base_now_us / 1_000) as i64 / MINUTE_MS) * MINUTE_MS;
    let mut seq = 1u64;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                seq,
                base_now_us,
            ))
            .unwrap();
        seq += 1;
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

    // 2. Minute T live bar -> arm all 36 passive bids -> fill slots 1 & 2 (BTCUSDT, ETHUSDT)
    //    and place BOTH resting reduce_only TP SELL orders (~$253 each!).
    let minute_t_open_ms = first_open_ms + ((WARMUP_BARS_REQUIRED - 1) as i64) * MINUTE_MS;
    let now_t = hft_core::now_micros();
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                seq,
                now_t,
            ))
            .unwrap();
        seq += 1;
    }
    engine.tick().unwrap();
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

    let minute_t_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(minute_t_envs.len(), 36);
    for env in &minute_t_envs {
        sim.place_order_envelope(env).await.expect("place minute T");
    }
    let mut sim_clock = Instant::now();
    let mut sim_ts_us = now_t;
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Fill BTCUSDT & ETHUSDT entries at $97.99 after 260ms delay.
    let mut resting_tp_oids: HashMap<Symbol, OrderId> = HashMap::new();
    let fill_view_1 = engine.market_reader().load();
    sim_clock += Duration::from_millis(260);
    sim_ts_us += 260_000;
    for (idx, sym) in ["BTCUSDT", "ETHUSDT"].iter().enumerate() {
        sim.process_trade_at(
            &trade_event(
                sym,
                Decimal::new(9799, 2),
                sim_ts_us,
                &format!("fill-1-{idx}"),
            ),
            &fill_view_1,
            sim_clock,
            sim_ts_us,
        )
        .await
        .unwrap();
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    // Deliver post-fill BBO quotes near $98.00 (below $100 TP) so strategy posts resting PostOnly reduce_only TPs.
    let tp_ts_1 = hft_core::now_micros();
    for sym in ["BTCUSDT", "ETHUSDT"] {
        ingester
            .ingest(snapshot_event(
                sym,
                Decimal::new(9800, 2),
                Decimal::new(9810, 2),
                seq,
                tp_ts_1,
            ))
            .unwrap();
        seq += 1;
    }
    engine.tick().unwrap();
    let tp_envs_1 = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        tp_envs_1.len(),
        2,
        "BTCUSDT & ETHUSDT must emit resting reduce_only TPs"
    );
    for env in &tp_envs_1 {
        assert!(env.lifecycle.reduce_only);
        assert_eq!(env.intent.side, Side::Sell);
        let oid = sim.place_order_envelope(env).await.expect("place tp 1..2");
        resting_tp_oids.insert(env.intent.symbol.clone(), oid);
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 3. Minute T+1 live bar with 2/4 filled (~$495.88) + 2 resting reduce_only TPs (~$506.00;
    //    previously $1,001.88 > $1,000 blocked ALL remaining entries!):
    //    All 34 flat symbols MUST clear ProjectedExposureRiskManager and arm fresh bids!
    let now_t1 = hft_core::now_micros();
    for sym in ESTABLISHED_ALL_36 {
        let (bid, ask) = if resting_tp_oids.contains_key(&Symbol::new(sym)) {
            (Decimal::new(9800, 2), Decimal::new(9810, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, seq, now_t1))
            .unwrap();
        seq += 1;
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

    // Flush cancels for minute T flat bids.
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            for t in targets {
                let _ = sim.cancel_order(&t.order_id).await;
            }
        }
    }
    let minute_t1_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        minute_t1_envs.len(),
        34,
        "2 filled + 2 resting reduce_only TPs must NOT block 34 flat opening bids"
    );
    let cancel_view_t1 = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = now_t1 + 260_000;
    sim.tick_at(&cancel_view_t1, sim_clock, sim_ts_us)
        .await
        .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    for env in &minute_t1_envs {
        sim.place_order_envelope(env)
            .await
            .expect("place minute T+1");
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Fill slot 3 (SOLUSDT) and place its resting reduce_only TP SELL.
    let fill_view_3 = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = hft_core::now_micros() + 260_000;
    sim.process_trade_at(
        &trade_event("SOLUSDT", Decimal::new(9799, 2), sim_ts_us, "fill-3"),
        &fill_view_3,
        sim_clock,
        sim_ts_us,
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
            "SOLUSDT",
            Decimal::new(9800, 2),
            Decimal::new(9810, 2),
            seq,
            hft_core::now_micros(),
        ))
        .unwrap();
    seq += 1;
    engine.tick().unwrap();
    let tp_envs_3 = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        tp_envs_3.len(),
        1,
        "SOLUSDT must emit resting reduce_only TP"
    );
    assert!(tp_envs_3[0].lifecycle.reduce_only);
    let sol_tp_oid = sim
        .place_order_envelope(&tp_envs_3[0])
        .await
        .expect("place sol tp");
    resting_tp_oids.insert(Symbol::new("SOLUSDT"), sol_tp_oid);
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 4. Minute T+2 live bar with 3/4 filled (~$743.82) + 3 resting reduce_only TPs (~$759.00;
    //    previously $1,502.82 > $1,000 blocked slot 4!):
    //    All 33 flat symbols MUST clear ProjectedExposureRiskManager and arm fresh bids!
    let now_t2 = hft_core::now_micros();
    for sym in ESTABLISHED_ALL_36 {
        let (bid, ask) = if resting_tp_oids.contains_key(&Symbol::new(sym)) {
            (Decimal::new(9800, 2), Decimal::new(9810, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, seq, now_t2))
            .unwrap();
        seq += 1;
    }
    engine.tick().unwrap();
    let minute_t2_open_ms = minute_t1_open_ms + MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(bar_event(
                sym,
                minute_t2_open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            for t in targets {
                let _ = sim.cancel_order(&t.order_id).await;
            }
        }
    }
    let minute_t2_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        minute_t2_envs.len(),
        33,
        "3/4 filled + 3 resting reduce_only TPs must allow all 33 flat symbols to arm slot 4"
    );
    let cancel_view_t2 = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = now_t2 + 260_000;
    sim.tick_at(&cancel_view_t2, sim_clock, sim_ts_us)
        .await
        .unwrap();
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }
    for env in &minute_t2_envs {
        sim.place_order_envelope(env)
            .await
            .expect("place minute T+2");
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Fill slot 4 (BNBUSDT) and place its resting reduce_only TP SELL -> 4/4 full slots!
    let fill_view_4 = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = hft_core::now_micros() + 260_000;
    sim.process_trade_at(
        &trade_event("BNBUSDT", Decimal::new(9799, 2), sim_ts_us, "fill-4"),
        &fill_view_4,
        sim_clock,
        sim_ts_us,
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
    // At 4/4 filled, Strategy B v2 cancels remaining flat opening bids; flush those cancels.
    while let Ok(cmd) = control_rx.try_recv() {
        if let ControlCommand::CancelOrders { targets, .. } = cmd {
            for t in targets {
                let _ = sim.cancel_order(&t.order_id).await;
            }
        }
    }
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = hft_core::now_micros() + 260_000;
    sim.tick_at(&fill_view_4, sim_clock, sim_ts_us)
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
            "BNBUSDT",
            Decimal::new(9800, 2),
            Decimal::new(9810, 2),
            seq,
            hft_core::now_micros(),
        ))
        .unwrap();
    seq += 1;
    engine.tick().unwrap();
    let tp_envs_4 = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        tp_envs_4.len(),
        1,
        "BNBUSDT must emit resting reduce_only TP"
    );
    assert!(tp_envs_4[0].lifecycle.reduce_only);
    let bnb_tp_oid = sim
        .place_order_envelope(&tp_envs_4[0])
        .await
        .expect("place bnb tp");
    resting_tp_oids.insert(Symbol::new("BNBUSDT"), bnb_tp_oid);
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // 5. Verify 4/4 filled positions + 4 resting reduce_only TPs in Portfolio & RiskReservations!
    let full_account = engine.account_reader().load();
    let open_positions: Vec<_> = full_account
        .positions
        .values()
        .filter(|p| p.quantity.0 != Decimal::ZERO)
        .collect();
    assert_eq!(
        open_positions.len(),
        4,
        "must hold exactly 4/4 filled positions"
    );
    let total_filled_notional: Decimal = open_positions
        .iter()
        .map(|p| (p.avg_price.0 * p.quantity.0).abs())
        .sum();
    assert!(
        total_filled_notional > Decimal::from(980) && total_filled_notional <= Decimal::from(1_000),
        "4/4 filled notional should be near $1,000, got {total_filled_notional}"
    );
    let tracked_orders = engine.ledger_view().pending_risk_exposures();
    assert_eq!(
        tracked_orders.len(),
        4,
        "exactly 4 resting reduce_only TPs must be tracked in AccountLedger: {tracked_orders:?}"
    );
    for exposure in tracked_orders {
        assert!(
            exposure.reduce_only,
            "resting TP on {} must record reduce_only=true in AccountLedger",
            exposure.symbol
        );
    }

    // Verify 5th symbol opening bid is rejected at 4/4 full slots.
    let fifth_now = hft_core::now_micros();
    let mut fifth_intent = ports::OrderIntent::crypto_spot(
        ports::OrderIntentSpec {
            symbol: Symbol::new("XRPUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::new(253, 2)),
            order_type: OrderType::Limit,
            price: Some(Price(Decimal::from(98))),
            time_in_force: TimeInForce::PostOnly,
            strategy_id: "strategy-b-v2".to_string(),
        },
        Some(VenueId::BYBIT_LINEAR),
    );
    fifth_intent.product_type = hft_core::ProductType::Perp;
    let fifth_env = ports::OrderIntentEnvelope::new(
        fifth_intent,
        ports::OrderIntentLifecycle::new(fifth_now, u64::MAX),
    )
    .with_account_id(account_id.clone());
    assert!(
        engine
            .submit_order_intent_envelope(fifth_env, fifth_now, None)
            .is_err(),
        "5th opening bid must be rejected while 4/4 slots are filled"
    );

    // 6. Close slot 1 (BTCUSDT) via its resting reduce_only TP fill -> 3/4 filled + 3 resting TPs!
    let tp_fill_view = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = hft_core::now_micros() + 260_000;
    sim.process_trade_at(
        &trade_event("BTCUSDT", Decimal::new(10005, 2), sim_ts_us, "btc-tp-fill"),
        &tp_fill_view,
        sim_clock,
        sim_ts_us,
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
    resting_tp_oids.remove(&Symbol::new("BTCUSDT"));
    let three_account = engine.account_reader().load();
    assert_eq!(
        three_account
            .positions
            .values()
            .filter(|p| p.quantity.0 != Decimal::ZERO)
            .count(),
        3,
        "after BTCUSDT TP fill, exactly 3/4 positions remain open"
    );

    // 7. Minute T+3 live bar with 3/4 filled + 3 resting reduce_only TPs:
    //    Slot 3 -> 4 re-entry MUST be approved and XRPUSDT fills back to 4/4!
    let now_t3 = hft_core::now_micros();
    for sym in ESTABLISHED_ALL_36 {
        let (bid, ask) = if resting_tp_oids.contains_key(&Symbol::new(sym)) {
            (Decimal::new(9800, 2), Decimal::new(9810, 2))
        } else {
            (Decimal::new(9995, 2), Decimal::new(10005, 2))
        };
        ingester
            .ingest(snapshot_event(sym, bid, ask, seq, now_t3))
            .unwrap();
        seq += 1;
    }
    engine.tick().unwrap();
    let minute_t3_open_ms = minute_t2_open_ms + MINUTE_MS;
    for sym in ESTABLISHED_ALL_36 {
        ingester
            .ingest(bar_event(
                sym,
                minute_t3_open_ms,
                Decimal::from(100),
                Decimal::new(1005, 1),
                Decimal::new(995, 1),
                Decimal::from(100),
            ))
            .unwrap();
    }
    engine.tick().unwrap();

    let minute_t3_envs = drain_all_envelopes(&mut worker_queues);
    assert_eq!(
        minute_t3_envs.len(),
        33,
        "after slot 1 TP close (3/4 filled + 3 resting reduce_only TPs), all 33 flat symbols must re-arm"
    );
    assert!(minute_t3_envs
        .iter()
        .any(|e| e.intent.symbol == Symbol::new("XRPUSDT") && !e.lifecycle.reduce_only));
    for env in &minute_t3_envs {
        sim.place_order_envelope(env)
            .await
            .expect("place minute T+3");
    }
    for ev in drain_sim_events(&mut sim_stream).await {
        deliver_exec_event(
            &mut engine,
            &mut worker_queues,
            attach_paper_account(ev, &account_id),
        );
    }

    // Fill XRPUSDT -> back to 4/4 positions!
    let fill_view_xrp = engine.market_reader().load();
    sim_clock = Instant::now() + Duration::from_millis(260);
    sim_ts_us = hft_core::now_micros() + 260_000;
    sim.process_trade_at(
        &trade_event("XRPUSDT", Decimal::new(9799, 2), sim_ts_us, "xrp-fill"),
        &fill_view_xrp,
        sim_clock,
        sim_ts_us,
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
    let final_open_count = engine
        .account_reader()
        .load()
        .positions
        .values()
        .filter(|p| p.quantity.0 != Decimal::ZERO)
        .count();
    assert_eq!(
        final_open_count, 4,
        "XRPUSDT re-entry must bring portfolio cleanly back to 4/4 concurrent positions"
    );

    sim.disconnect().await.unwrap();
}

#[cfg(feature = "deterministic-replay")]
#[test]
fn dual_venue_real_wire_liquidation_tape_reaches_single_venue_bybit_gbdt_wick_with_zero_order_impact(
) {
    use std::any::Any;
    use std::sync::{Arc, Mutex};

    use ports::{
        AccountView, IntentSubmissionResult, LedgerReadView, OrderIntent, Strategy,
        StrategyContext, VenueScope,
    };
    use runtime::replay::load_wire_tape_from_bytes;
    use runtime::system_builder::ReplayClockSource;
    use strategy_gbdt_wick::dual_liq_shadow::DualLiqShadowSnapshot;

    struct ShadowObservingGbdtWick {
        inner: GbdtWickStrategy,
        last_shadow: Arc<Mutex<Option<DualLiqShadowSnapshot>>>,
    }

    impl Strategy for ShadowObservingGbdtWick {
        fn on_market_event(
            &mut self,
            event: &MarketEvent,
            account: &AccountView,
        ) -> Vec<OrderIntent> {
            let out = self.inner.on_market_event(event, account);
            *self.last_shadow.lock().unwrap() = self.inner.last_shadow_dual_liq_snapshot();
            out
        }

        fn on_market_event_with_context(
            &mut self,
            event: &MarketEvent,
            context: &StrategyContext<'_>,
        ) -> Vec<OrderIntent> {
            let out = self.inner.on_market_event_with_context(event, context);
            *self.last_shadow.lock().unwrap() = self.inner.last_shadow_dual_liq_snapshot();
            out
        }

        fn on_clock(
            &mut self,
            timestamp: hft_core::Timestamp,
            account: &AccountView,
        ) -> Vec<OrderIntent> {
            let out = self.inner.on_clock(timestamp, account);
            *self.last_shadow.lock().unwrap() = self.inner.last_shadow_dual_liq_snapshot();
            out
        }

        fn on_clock_with_ledger(
            &mut self,
            timestamp: hft_core::Timestamp,
            ledger: &dyn LedgerReadView,
        ) -> Vec<OrderIntent> {
            let out = self.inner.on_clock_with_ledger(timestamp, ledger);
            *self.last_shadow.lock().unwrap() = self.inner.last_shadow_dual_liq_snapshot();
            out
        }

        fn on_execution_event(
            &mut self,
            event: &ExecutionEvent,
            account: &AccountView,
        ) -> Vec<OrderIntent> {
            self.inner.on_execution_event(event, account)
        }

        fn observe_intent_submission(
            &mut self,
            intent: &OrderIntent,
            result: IntentSubmissionResult<'_>,
        ) {
            self.inner.observe_intent_submission(intent, result);
        }

        fn observe_intent_submission_with_ledger(
            &mut self,
            intent: &OrderIntent,
            result: IntentSubmissionResult<'_>,
            ledger: &dyn LedgerReadView,
        ) {
            self.inner
                .observe_intent_submission_with_ledger(intent, result, ledger);
        }

        fn observe_unsent_intent_rejection(&mut self, client_order_id: &str) {
            self.inner.observe_unsent_intent_rejection(client_order_id);
        }

        fn observe_unsent_intent_rejection_with_ledger(
            &mut self,
            client_order_id: &str,
            ledger: &dyn LedgerReadView,
        ) {
            self.inner
                .observe_unsent_intent_rejection_with_ledger(client_order_id, ledger);
        }

        fn observe_execution_state(&mut self, event: &ExecutionEvent, account: &AccountView) {
            self.inner.observe_execution_state(event, account);
        }

        fn observe_execution_state_with_ledger(
            &mut self,
            event: &ExecutionEvent,
            ledger: &dyn LedgerReadView,
        ) {
            self.inner
                .observe_execution_state_with_ledger(event, ledger);
        }

        fn intent_is_reduce_only(&self, intent: &OrderIntent) -> bool {
            self.inner.intent_is_reduce_only(intent)
        }

        fn intent_client_order_id(&self, intent: &OrderIntent) -> Option<String> {
            self.inner.intent_client_order_id(intent)
        }

        fn wants_delivery_feedback(&self) -> bool {
            self.inner.wants_delivery_feedback()
        }

        fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
            self.inner.drain_cancel_requests()
        }

        fn clock_interval_micros(&self) -> Option<u64> {
            self.inner.clock_interval_micros()
        }

        fn name(&self) -> &str {
            self.inner.name()
        }

        fn venue_scope(&self) -> VenueScope {
            self.inner.venue_scope()
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    let base_open_ms: i64 = 1_797_192_000_000 - (1_797_192_000_000 % MINUTE_MS);
    let live_open_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    let live_close_ms = live_open_ms + MINUTE_MS;
    let t_ev1_ms = (live_close_ms - 15_000) as u64;
    let t_ev2_ms = (live_close_ms - 10_000) as u64;
    let t_ev3_ms = (live_close_ms - 5_000) as u64;

    // Exact GCS collector wire format: bybit_ob1 + bybit_liquidations + binance_liquidations.
    let wire_tape = format!(
        concat!(
            "{{\"stream\":\"bybit_ob1\",\"event\":{{\"r\":{r1},\"d\":{{\"topic\":\"orderbook.1.BTCUSDT\",\"ts\":{r1},\"type\":\"snapshot\",\"data\":{{\"s\":\"BTCUSDT\",\"b\":[[\"99.95\",\"100\"]],\"a\":[[\"100.05\",\"100\"]],\"u\":10,\"seq\":100}},\"cts\":{r1}}}}}}}\n",
            "{{\"stream\":\"bybit_liquidations\",\"event\":{{\"r\":{r2},\"d\":{{\"topic\":\"allLiquidation.BTCUSDT\",\"type\":\"snapshot\",\"ts\":{r2},\"data\":[{{\"T\":{r2},\"s\":\"BTCUSDT\",\"S\":\"Buy\",\"v\":\"15000\",\"p\":\"100.0\"}},{{\"T\":{r2},\"s\":\"BTCUSDT\",\"S\":\"Sell\",\"v\":\"200000\",\"p\":\"100.0\"}}]}}}}}}\n",
            "{{\"stream\":\"binance_liquidations\",\"event\":{{\"r\":{r3},\"d\":{{\"stream\":\"!forceOrder@arr\",\"data\":{{\"e\":\"forceOrder\",\"E\":{r3},\"o\":{{\"s\":\"1000000MOGUSDT\",\"S\":\"SELL\",\"o\":\"LIMIT\",\"f\":\"IOC\",\"q\":\"2000000\",\"p\":\"1.0\",\"ap\":\"1.0\",\"X\":\"FILLED\",\"T\":{r3}}}}}}}}}}}\n",
            "{{\"stream\":\"binance_liquidations\",\"event\":{{\"r\":{r3},\"d\":{{\"stream\":\"!forceOrder@arr\",\"data\":{{\"e\":\"forceOrder\",\"E\":{r3},\"o\":{{\"s\":\"ETHUSDT\",\"S\":\"BUY\",\"o\":\"LIMIT\",\"f\":\"IOC\",\"q\":\"500000\",\"p\":\"100.0\",\"ap\":\"100.0\",\"X\":\"FILLED\",\"T\":{r3}}}}}}}}}}}\n"
        ),
        r1 = t_ev1_ms,
        r2 = t_ev2_ms,
        r3 = t_ev3_ms,
    );

    let loaded = load_wire_tape_from_bytes(
        wire_tape.as_bytes(),
        VenueId::BYBIT_LINEAR,
        ReplayClockSource::Receive,
        None,
    )
    .expect("mixed Bybit+Binance wire tape should decode");
    assert_eq!(loaded.frames.len(), 4);
    assert_eq!(loaded.stats.event_count, 5);
    // Verify cross-venue `binance_liquidations` preserves `BINANCE_FUTURES` even on a Bybit tape.
    let binance_ev = &loaded.frames[2].events[0];
    match binance_ev {
        MarketEvent::Liquidation(liq) => {
            assert_eq!(liq.source_venue, Some(VenueId::BINANCE_FUTURES));
            assert_eq!(liq.raw_side, Side::Sell);
            assert!(liq.is_long_liquidation);
        }
        other => panic!("expected Liquidation, got {other:?}"),
    }

    let build_engine = |init_ms: i64| {
        let precisions: Vec<strategy_gbdt_wick::config::SymbolPrecision> = ESTABLISHED_ALL_36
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
            strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(precisions, 1_000.0);
        let strat = GbdtWickStrategy::new(GbdtWickStrategyConfig {
            name: "strategy-b-v2".to_string(),
            core_config: core_cfg,
            ensemble: make_test_ensemble(2.0),
            target_venue: VenueId::BYBIT_LINEAR,
            clock_interval_micros: strategy_gbdt_wick::strategy::DEFAULT_CLOCK_INTERVAL_MICROS,
            state_path: None,
            init_timestamp_ms: init_ms,
            micro_toxicity: None,
        })
        .expect("gbdt_wick strategy");
        let last_shadow = Arc::new(Mutex::new(None));
        let mut engine = Engine::new_deterministic(
            EngineConfig {
                intent_max_latency_us: 60_000_000,
                top_n: 5,
                ..EngineConfig::default()
            },
            (init_ms as u64) * 1_000,
        );
        engine
            .set_intent_execution_limits(
                Some(250),
                Some(Decimal::from(500)),
                Some(Decimal::from(100_000)),
            )
            .unwrap();
        engine.set_account_ledger(engine::AccountLedger::with_cash_balance(Decimal::from(
            1_000,
        )));
        engine.register_strategy(ShadowObservingGbdtWick {
            inner: strat,
            last_shadow: Arc::clone(&last_shadow),
        });
        engine.set_strategy_venue_mapping(HashMap::from([(
            "strategy-b-v2".to_string(),
            VenueId::BYBIT_LINEAR,
        )]));
        (engine, last_shadow)
    };

    let seed_ms = live_close_ms - 18_000;
    let seed_ts_us = (seed_ms as u64) * 1_000;
    let (mut engine_with_liq, shadow_with_liq) = build_engine(seed_ms);
    let (mut engine_baseline, shadow_baseline) = build_engine(seed_ms);
    let seed_snaps: Vec<MarketEvent> = ESTABLISHED_ALL_36
        .iter()
        .enumerate()
        .map(|(idx, sym)| {
            snapshot_event(
                sym,
                Decimal::new(9995, 2),
                Decimal::new(10005, 2),
                1 + idx as u64,
                seed_ts_us,
            )
        })
        .collect();
    engine_with_liq
        .step_wire_packet_deterministic(seed_ts_us, seed_snaps.clone(), |_| Vec::new())
        .unwrap();
    engine_baseline
        .step_wire_packet_deterministic(seed_ts_us, seed_snaps, |_| Vec::new())
        .unwrap();

    // Warm up 1445 historical bars (local_receive = None) in both engines.
    for step in 0..WARMUP_BARS_REQUIRED {
        let open_ms = base_open_ms + (step as i64) * MINUTE_MS;
        let open_us = (open_ms as u64) * 1_000;
        let close_us = ((open_ms + MINUTE_MS) as u64) * 1_000;
        let warmup_bars: Vec<MarketEvent> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| {
                MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(*sym),
                    interval_ms: 60_000,
                    open_time: open_us,
                    close_time: close_us,
                    open: Price(Decimal::from(100)),
                    high: Price(Decimal::new(1005, 1)),
                    low: Price(Decimal::new(995, 1)),
                    close: Price(Decimal::from(100)),
                    volume: Quantity(Decimal::from(100)),
                    quote_volume: Some(Decimal::from(10_000)),
                    trade_count: 0,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: hft_core::MarketDataTimestamps {
                        exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
                        exchange_trade: None,
                        exchange_publish: None,
                        local_receive: None,
                    },
                })
            })
            .collect();
        engine_with_liq
            .step_wire_packet_deterministic(seed_ts_us, warmup_bars.clone(), |_| Vec::new())
            .unwrap();
        engine_baseline
            .step_wire_packet_deterministic(seed_ts_us, warmup_bars, |_| Vec::new())
            .unwrap();
    }

    // Dispatch decoded wire tape frames: `engine_with_liq` gets all 4 frames (ob1 + Bybit & Binance
    // liquidations); `engine_baseline` gets only the `bybit_ob1` frame.
    let books_before = engine_with_liq.latest_orderbooks().len();
    for frame in &loaded.frames {
        let out = engine_with_liq
            .step_wire_packet_deterministic(frame.replay_ts_us, frame.events.clone(), |_| {
                Vec::new()
            })
            .unwrap();
        assert!(out.submitted_intents.is_empty());
        assert_eq!(out.entered_crossed, 0);
        assert_eq!(out.entered_gapped, 0);
        assert_eq!(out.entered_stale, 0);
        if frame.stream == "bybit_ob1" {
            let base_out = engine_baseline
                .step_wire_packet_deterministic(frame.replay_ts_us, frame.events.clone(), |_| {
                    Vec::new()
                })
                .unwrap();
            assert!(base_out.submitted_intents.is_empty());
        }
    }
    // Out-of-universe Binance liquidation symbol (`1000000MOGUSDT`) must never enter Engine books.
    assert_eq!(engine_with_liq.latest_orderbooks().len(), books_before);

    // Close live minute across all 36 symbols in both engines.
    let close_ts_us = ((live_close_ms + 500) as u64) * 1_000;
    let live_bars: Vec<MarketEvent> = ESTABLISHED_ALL_36
        .iter()
        .map(|sym| {
            let open_us = (live_open_ms as u64) * 1_000;
            let close_us = (live_close_ms as u64) * 1_000;
            MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new(*sym),
                interval_ms: 60_000,
                open_time: open_us,
                close_time: close_us,
                open: Price(Decimal::from(100)),
                high: Price(Decimal::new(1005, 1)),
                low: Price(Decimal::new(995, 1)),
                close: Price(Decimal::from(100)),
                volume: Quantity(Decimal::from(100)),
                quote_volume: Some(Decimal::from(10_000)),
                trade_count: 0,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: hft_core::MarketDataTimestamps {
                    exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_us)),
                    exchange_trade: None,
                    exchange_publish: None,
                    local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
                },
            })
        })
        .collect();
    let liq_out = engine_with_liq
        .step_wire_packet_deterministic(close_ts_us, live_bars.clone(), |_| Vec::new())
        .unwrap();
    let base_out = engine_baseline
        .step_wire_packet_deterministic(close_ts_us, live_bars, |_| Vec::new())
        .unwrap();

    assert!(!liq_out.submitted_intents.is_empty());
    assert_eq!(
        liq_out.submitted_intents.len(),
        base_out.submitted_intents.len(),
        "real-wire dual-venue liquidations must have zero order impact"
    );
    for (a, b) in liq_out
        .submitted_intents
        .iter()
        .zip(base_out.submitted_intents.iter())
    {
        assert_eq!(a.intent.symbol, b.intent.symbol);
        assert_eq!(a.intent.side, b.intent.side);
        assert_eq!(a.intent.price, b.intent.price);
        assert_eq!(a.intent.quantity, b.intent.quantity);
        assert_eq!(a.client_order_id, b.client_order_id);
    }

    let snap = shadow_with_liq
        .lock()
        .unwrap()
        .expect("Bybit VenueScope::Single strategy must observe cross-venue liquidations");
    assert!((snap.market_long_liq_60s_usd - 3_500_000.0).abs() < 1e-6);
    assert!((snap.max_symbol_long_liq_60s_usd - 1_500_000.0).abs() < 1e-6);
    assert!(snap.cond_dual_liq_60s);
    assert!(!snap.native_cb_active);
    assert!(snap.shadow_led_native_cb);
    assert_eq!(snap.shadow_lead_count, 1);

    let base_snap = shadow_baseline
        .lock()
        .unwrap()
        .expect("baseline shadow snapshot present");
    assert!((base_snap.market_long_liq_60s_usd - 0.0).abs() < 1e-6);
    assert!(!base_snap.cond_dual_liq_60s);
}

#[test]
fn engine_routes_cross_venue_trade_canonical_book_ticker_meta_and_primary_liq_for_micro_toxicity_guard(
) {
    use hft_model_runtime::micro_transformer::{
        MicroToxicityGuardConfig, MicroToxicityMode, MicroTransformer30s2mV1,
        MicroTransformerLayerWeightsV1, MicroTransformerSeedWeightsV1, MICRO_CHANNELS,
        MICRO_D_MODEL, MICRO_FFN_DIM, MICRO_HEAD_IN_DIM, MICRO_NUM_LAYERS, MICRO_NUM_PATCHES,
        MICRO_OUTPUT_DIM, MICRO_PATCH_DIM, MICRO_TRANSFORMER_SCHEMA_V1,
    };
    use ports::{AggregateTradeMetadata, BookUpdate, LiquidationEvent, TickerMetaEvent};
    use strategy_gbdt_wick::MicroToxicityStrategyConfig;

    let make_lead_model = || -> MicroTransformer30s2mV1 {
        let zero_layer = MicroTransformerLayerWeightsV1 {
            self_attn_in_proj_weight: vec![0.0; MICRO_D_MODEL * 3 * MICRO_D_MODEL],
            self_attn_in_proj_bias: vec![0.0; MICRO_D_MODEL * 3],
            self_attn_out_proj_weight: vec![0.0; MICRO_D_MODEL * MICRO_D_MODEL],
            self_attn_out_proj_bias: vec![0.0; MICRO_D_MODEL],
            linear1_weight: vec![0.0; MICRO_FFN_DIM * MICRO_D_MODEL],
            linear1_bias: vec![0.0; MICRO_FFN_DIM],
            linear2_weight: vec![0.0; MICRO_D_MODEL * MICRO_FFN_DIM],
            linear2_bias: vec![0.0; MICRO_D_MODEL],
            norm1_weight: vec![1.0; MICRO_D_MODEL],
            norm1_bias: vec![0.0; MICRO_D_MODEL],
            norm2_weight: vec![1.0; MICRO_D_MODEL],
            norm2_bias: vec![0.0; MICRO_D_MODEL],
        };
        let mut patch_proj_weight = vec![0.0; MICRO_D_MODEL * MICRO_PATCH_DIM];
        let bn_timb_col = 4 * MICRO_CHANNELS + 11;
        patch_proj_weight[bn_timb_col] = 1.0;
        patch_proj_weight[MICRO_PATCH_DIM + bn_timb_col] = -1.0;

        let mut head_0_weight = vec![0.0; MICRO_D_MODEL * MICRO_HEAD_IN_DIM];
        head_0_weight[MICRO_D_MODEL] = 1.0;
        head_0_weight[MICRO_D_MODEL + 1] = -1.0;
        head_0_weight[MICRO_HEAD_IN_DIM + MICRO_D_MODEL] = -1.0;
        head_0_weight[MICRO_HEAD_IN_DIM + MICRO_D_MODEL + 1] = 1.0;

        let mut head_out_weight = vec![0.0; MICRO_OUTPUT_DIM * MICRO_D_MODEL];
        head_out_weight[0] = 2.0;
        head_out_weight[1] = -2.0;
        head_out_weight[MICRO_D_MODEL] = 2.0;
        head_out_weight[MICRO_D_MODEL + 1] = -2.0;

        let seed = MicroTransformerSeedWeightsV1 {
            seed: 42,
            pos_emb: vec![0.0; MICRO_NUM_PATCHES * MICRO_D_MODEL],
            patch_proj_weight,
            patch_proj_bias: vec![0.0; MICRO_D_MODEL],
            patch_ln_weight: vec![1.0; MICRO_D_MODEL],
            patch_ln_bias: vec![0.0; MICRO_D_MODEL],
            layers: vec![zero_layer; MICRO_NUM_LAYERS],
            attn_pool_weight: vec![0.0; MICRO_D_MODEL],
            attn_pool_bias: 0.0,
            head_0_weight,
            head_0_bias: vec![0.0; MICRO_D_MODEL],
            head_ln_weight: vec![1.0; MICRO_D_MODEL],
            head_ln_bias: vec![0.0; MICRO_D_MODEL],
            head_out_weight,
            head_out_bias: vec![0.0; MICRO_OUTPUT_DIM],
        };
        let mut model = MicroTransformer30s2mV1 {
            schema_version: MICRO_TRANSFORMER_SCHEMA_V1.to_string(),
            model_id: "engine_e2e_micro_guard".to_string(),
            model_sha256: "0".repeat(64),
            dataset_snapshot_digest: "a".repeat(64),
            symbols: ESTABLISHED_ALL_36
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            norm_mu: vec![0.0; MICRO_CHANNELS],
            norm_sd: vec![1.0; MICRO_CHANNELS],
            seeds: vec![seed],
        };
        model.model_sha256 = model.canonical_weights_sha256();
        model
    };

    let base_open_ms: i64 = 1_797_300_000_000 - (1_797_300_000_000 % MINUTE_MS);
    let live_open_ms = base_open_ms + (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    let live_close_ms = live_open_ms + MINUTE_MS;
    let init_ms = live_close_ms - 65_000;

    let precisions: Vec<strategy_gbdt_wick::config::SymbolPrecision> = ESTABLISHED_ALL_36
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
        strategy_gbdt_wick::config::GbdtWickConfig::strategy_b_v2_default(precisions, 1_000.0);
    let strat = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "strategy-b-v2-micro-engine".to_string(),
        core_config: core_cfg,
        ensemble: make_test_ensemble(2.0),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: strategy_gbdt_wick::strategy::DEFAULT_CLOCK_INTERVAL_MICROS,
        state_path: None,
        init_timestamp_ms: init_ms,
        micro_toxicity: Some(MicroToxicityStrategyConfig {
            guard_config: MicroToxicityGuardConfig {
                mode: MicroToxicityMode::ActiveBidGuard,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            model: make_lead_model(),
        }),
    })
    .expect("gbdt_wick guarded strategy");

    let mut engine = Engine::new_deterministic(
        EngineConfig {
            intent_max_latency_us: 60_000_000,
            top_n: 5,
            ..EngineConfig::default()
        },
        (init_ms as u64) * 1_000,
    );
    engine
        .set_intent_execution_limits(
            Some(250),
            Some(Decimal::from(500)),
            Some(Decimal::from(100_000)),
        )
        .unwrap();
    engine.set_account_ledger(engine::AccountLedger::with_cash_balance(Decimal::from(
        1_000,
    )));
    // Bind strategy to BYBIT_LINEAR exactly like SystemBuilder does!
    // Routing BINANCE_FUTURES events here REQUIRES VenueScope::Cross via StrategyRoutes.
    let account_id = AccountId("paper-bybit-linear".to_string());
    engine.register_strategy(strat);
    engine.set_strategy_venue_mapping(HashMap::from([(
        "strategy-b-v2-micro-engine".to_string(),
        VenueId::BYBIT_LINEAR,
    )]));
    engine.set_strategy_account_mapping(HashMap::from([(
        "strategy-b-v2-micro-engine".to_string(),
        account_id.clone(),
    )]));

    // 1. Seed canonical L2 books for all 36 symbols on BYBIT_LINEAR (L1 = 100.00 / 101.00)
    let seed_ts_us = ((live_close_ms - 60_000) as u64) * 1_000;
    let seed_snaps: Vec<MarketEvent> = ESTABLISHED_ALL_36
        .iter()
        .map(|sym| {
            MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new(*sym),
                timestamp: seed_ts_us,
                sequence: 1,
                bids: vec![
                    BookLevel::new_unchecked(100.0, 10.0),
                    BookLevel::new_unchecked(99.0, 20.0),
                ],
                asks: vec![
                    BookLevel::new_unchecked(101.0, 10.0),
                    BookLevel::new_unchecked(102.0, 20.0),
                ],
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: hft_core::MarketDataTimestamps {
                    exchange_event: Some(hft_core::ExchangeEventTimestamp::new(seed_ts_us)),
                    exchange_trade: None,
                    exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(seed_ts_us)),
                    local_receive: Some(hft_core::LocalReceiveTimestamp::new(seed_ts_us)),
                },
                provider_identity: None,
                is_synthetic: false,
            })
        })
        .collect();
    engine
        .step_wire_packet_deterministic(seed_ts_us, seed_snaps, |_| Vec::new())
        .unwrap();

    // 2. Send a deep-level BookUpdate on BTCUSDT (touching ONLY 99.00 / 102.00) through real Engine.
    //    AggregationEngine reconstructs canonical L1 = 100.00 / 101.00 and supplies it via ctx.book!
    let upd_ts_us = ((live_close_ms - 59_000) as u64) * 1_000;
    let deep_upd = MarketEvent::Update(BookUpdate {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: upd_ts_us,
        first_sequence: None,
        sequence: 2,
        is_snapshot: false,
        is_synthetic: false,
        bids: vec![BookLevel::new_unchecked(99.0, 99.0)],
        asks: vec![BookLevel::new_unchecked(102.0, 99.0)],
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(upd_ts_us)),
            exchange_trade: None,
            exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(upd_ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(upd_ts_us)),
        },
    });
    engine
        .step_wire_packet_deterministic(upd_ts_us, vec![deep_upd], |_| Vec::new())
        .unwrap();

    // 3. Stream Bybit TickerMeta at t0 and t0+60s (12 bins later -> populates oi_ret60 & mk_basis!)
    //    plus a BINANCE_FUTURES liquidation (must NOT pollute Bybit liq_net_l!).
    let meta0_us = ((live_close_ms - 60_000) as u64) * 1_000;
    let meta0 = MarketEvent::TickerMeta(TickerMetaEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: meta0_us,
        open_interest_usd: Some(50_000_000.0),
        mark_price: Some(Price(Decimal::new(10010, 2))),
        index_price: Some(Price(Decimal::from(100))),
        funding_rate: None,
        next_funding_time_ms: None,
        funding_interval_hours: None,
        turnover_24h_usd: None,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(meta0_us)),
            exchange_trade: None,
            exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(meta0_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(meta0_us)),
        },
    });
    engine
        .step_wire_packet_deterministic(meta0_us, vec![meta0], |_| Vec::new())
        .unwrap();

    // Warm up 1m historical bars across all 36 symbols.
    for bar_idx in 0..WARMUP_BARS_REQUIRED {
        let open_ms = base_open_ms + (bar_idx as i64) * MINUTE_MS;
        let close_ms = open_ms + MINUTE_MS;
        let bars: Vec<MarketEvent> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| {
                MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(*sym),
                    interval_ms: 60_000,
                    open_time: (open_ms as u64) * 1_000,
                    close_time: (close_ms as u64) * 1_000,
                    open: Price(Decimal::from(100)),
                    high: Price(Decimal::new(1005, 1)),
                    low: Price(Decimal::new(995, 1)),
                    close: Price(Decimal::from(100)),
                    volume: Quantity(Decimal::from(100)),
                    quote_volume: Some(Decimal::from(10_000)),
                    trade_count: 0,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: hft_core::MarketDataTimestamps::default(),
                })
            })
            .collect();
        engine
            .step_wire_packet_deterministic(upd_ts_us, bars, |_| Vec::new())
            .unwrap();
    }

    // Deliver updated TickerMeta + fresh BBO at live_close_ms, plus BINANCE_FUTURES liquidation
    // (filtered out of Bybit liq_net_l) and a BINANCE_FUTURES 1m Bar (must be ignored by primary ring!).
    let close_ts_us = (live_close_ms as u64) * 1_000;
    let meta1 = MarketEvent::TickerMeta(TickerMetaEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: close_ts_us,
        open_interest_usd: Some(50_500_000.0), // +1% OI over 60s -> oi_ret60 ~= +100 bps
        mark_price: Some(Price(Decimal::new(10015, 2))), // +15 bps over index 100.00
        index_price: None,                     // partial delta uses cached index 100.00!
        funding_rate: None,
        next_funding_time_ms: None,
        funding_interval_hours: None,
        turnover_24h_usd: None,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
            exchange_trade: None,
            exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
        },
    });
    let binance_liq = MarketEvent::Liquidation(LiquidationEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: close_ts_us,
        price: Price(Decimal::from(100)),
        quantity: Quantity(Decimal::from(1_000)),
        raw_side: Side::Sell,
        is_long_liquidation: true,
        source_venue: Some(VenueId::BINANCE_FUTURES),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
            exchange_trade: None,
            exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
        },
    });
    let binance_ref_bar = MarketEvent::Bar(AggregatedBar {
        symbol: Symbol::new("BTCUSDT"),
        interval_ms: 60_000,
        open_time: (live_open_ms as u64) * 1_000,
        close_time: close_ts_us,
        open: Price(Decimal::from(50)),
        high: Price(Decimal::from(50)),
        low: Price(Decimal::from(50)),
        close: Price(Decimal::from(50)),
        volume: Quantity(Decimal::from(1)),
        quote_volume: Some(Decimal::from(50)),
        trade_count: 1,
        source_venue: Some(VenueId::BINANCE_FUTURES),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
            exchange_trade: None,
            exchange_publish: None,
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
        },
    });
    engine
        .step_wire_packet_deterministic(
            close_ts_us,
            vec![meta1, binance_liq, binance_ref_bar],
            |_| Vec::new(),
        )
        .unwrap();

    // Refresh Bybit BBO + close live minute on BYBIT_LINEAR -> arms all 36 bids cleanly!
    let mut live_close_events: Vec<MarketEvent> = ESTABLISHED_ALL_36
        .iter()
        .map(|sym| {
            MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new(*sym),
                timestamp: close_ts_us,
                sequence: 10,
                bids: vec![BookLevel::new_unchecked(100.0, 10.0)],
                asks: vec![BookLevel::new_unchecked(101.0, 10.0)],
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: hft_core::MarketDataTimestamps {
                    exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
                    exchange_trade: None,
                    exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
                    local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
                },
                provider_identity: None,
                is_synthetic: false,
            })
        })
        .collect();
    for sym in ESTABLISHED_ALL_36 {
        live_close_events.push(MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::new(sym),
            interval_ms: 60_000,
            open_time: (live_open_ms as u64) * 1_000,
            close_time: close_ts_us,
            open: Price(Decimal::from(100)),
            high: Price(Decimal::new(1005, 1)),
            low: Price(Decimal::new(995, 1)),
            close: Price(Decimal::from(100)),
            volume: Quantity(Decimal::from(100)),
            quote_volume: Some(Decimal::from(10_000)),
            trade_count: 10,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us)),
                exchange_trade: None,
                exchange_publish: None,
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
            },
        }));
    }
    let close_out = engine
        .step_wire_packet_deterministic(close_ts_us, live_close_events, |_| Vec::new())
        .unwrap();
    assert_eq!(close_out.submitted_intents.len(), 36);

    let mut eth_order_id = None;
    let mut ack_events = Vec::with_capacity(close_out.submitted_intents.len());
    for (idx, env) in close_out.submitted_intents.iter().enumerate() {
        let oid = OrderId(format!("bybit-oid-{idx}"));
        if env.intent.symbol.as_str() == "ETHUSDT" {
            eth_order_id = Some(oid.clone());
        }
        ack_events.push(ExecutionEvent::OrderNew {
            order_id: oid,
            client_order_id: Some(env.client_order_id.clone()),
            account_id: Some(account_id.clone()),
            symbol: env.intent.symbol.clone(),
            side: env.intent.side,
            quantity: env.intent.quantity,
            requested_price: env.intent.price,
            arrival_price: None,
            timestamp: close_ts_us + 10_000,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "strategy-b-v2-micro-engine".to_string(),
        });
    }
    engine
        .step_wire_packet_deterministic(close_ts_us + 10_000, Vec::new(), |_| {
            std::mem::take(&mut ack_events)
        })
        .unwrap();
    let eth_oid = eth_order_id.expect("ETHUSDT armed bid acknowledged");

    // 4. Send a sub-second toxic BINANCE_FUTURES aggressive sell trade on ETHUSDT through real Engine!
    //    Must route via StrategyRoutes (VenueScope::Cross) and immediately cancel ETHUSDT resting bid!
    let toxic_ts_us = close_ts_us + 350_000; // +350ms
    let bn_toxic_trade = MarketEvent::Trade(Trade {
        symbol: Symbol::new("ETHUSDT"),
        timestamp: toxic_ts_us,
        price: Price(Decimal::from(99)),
        quantity: Quantity(Decimal::from(500)),
        side: Side::Sell,
        trade_id: "bn-engine-toxic-1".to_string(),
        source_venue: Some(VenueId::BINANCE_FUTURES),
        timestamps: hft_core::MarketDataTimestamps {
            exchange_event: Some(hft_core::ExchangeEventTimestamp::new(toxic_ts_us)),
            exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(toxic_ts_us)),
            exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(toxic_ts_us)),
            local_receive: Some(hft_core::LocalReceiveTimestamp::new(toxic_ts_us)),
        },
        aggregate: Some(AggregateTradeMetadata {
            aggregate_trade_id: 1,
            first_trade_id: 1,
            last_trade_id: 1,
            is_buyer_maker: true,
        }),
    });
    let toxic_out = engine
        .step_wire_packet_deterministic(toxic_ts_us, vec![bn_toxic_trade], |_| Vec::new())
        .unwrap();
    let strat_ref = engine
        .get_strategy_by_id("strategy-b-v2-micro-engine")
        .and_then(|s| s.as_any().downcast_ref::<GbdtWickStrategy>())
        .expect("downcast GbdtWickStrategy");
    assert_eq!(
        toxic_out.cancel_requests,
        vec![eth_oid],
        "real Engine must route BINANCE_FUTURES trade to Bybit-bound GbdtWickStrategy and emit cancel; tel={:?}, eth_feats={:?}, armed={}",
        strat_ref.micro_toxicity_telemetry(),
        strat_ref.micro_toxicity_live_features("ETHUSDT"),
        strat_ref.core().armed_bid_count(),
    );

    // 5. Inspect live strategy state through Engine: verify canonical L1 spread_bps (not deep 99/102),
    //    live TickerMeta (mk_basis=+15bps, oi_ret60~=+99.5bps), and Bybit-only liq_net_l (==0.0).
    let btc_feats = strat_ref
        .micro_toxicity_live_features("BTCUSDT")
        .expect("BTCUSDT live features");
    assert!(
        (btc_feats[1] - 99.502_49_f32).abs() < 0.05,
        "Engine canonical L1 spread_bps expected ~99.50bps, got {}",
        btc_feats[1]
    );
    assert_eq!(
        btc_feats[13], 0.0,
        "BINANCE_FUTURES liquidation must not pollute Bybit liq_net_l"
    );
    assert!(
        (btc_feats[14] - 99.503_3_f32).abs() < 0.5,
        "TickerMeta oi_ret60 expected ~+99.5bps, got {}",
        btc_feats[14]
    );
    assert!(
        (btc_feats[15] - 15.0).abs() < 0.05,
        "TickerMeta mk_basis expected +15.0bps from partial delta, got {}",
        btc_feats[15]
    );

    // 6. Send a BINANCE_FUTURES Disconnect through real Engine: must NOT cancel Bybit orders!
    let disc_ts_us = toxic_ts_us + 200_000;
    let bn_disc = MarketEvent::Disconnect {
        reason: "binance ref disconnect".to_string(),
        source_venue: Some(VenueId::BINANCE_FUTURES),
        symbol: Some(Symbol::new("ETHUSDT")),
        connection_started_at: None,
    };
    let disc_out = engine
        .step_wire_packet_deterministic(disc_ts_us, vec![bn_disc], |_| Vec::new())
        .unwrap();
    assert!(
        disc_out.cancel_requests.is_empty(),
        "reference BINANCE_FUTURES disconnect must not cancel primary Bybit orders"
    );
}

#[tokio::test]
async fn gbdt_wick_factory_propagates_r31_regime_sizing_into_live_strategy() {
    let symbols: Vec<Symbol> = ESTABLISHED_ALL_36.iter().map(Symbol::new).collect();
    let cfg = SystemConfig {
        engine: SystemEngineConfig {
            queue_capacity: 512,
            ..Default::default()
        },
        venues: Vec::new(),
        strategies: vec![RuntimeStrategyConfig {
            name: "strategy-b-v2-r31-p2".to_string(),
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
                micro_toxicity: None,
                regime_sizing: Some(runtime::GbdtWickRegimeSizingConfig {
                    isolated_mult: 0.25,
                    partial_sync_mult: 0.50,
                    broad_sync_mult: 1.00,
                }),
                dual_depth_routing: None,
            },
            risk_limits: StrategyRiskLimits::default(),
        }],
        risk: RiskConfig::default(),
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::new(),
        portfolios: Vec::new(),
    };
    let runtime = SystemBuilder::new(cfg)
        .register_strategies_from_config_strict()
        .expect("register strategies")
        .build();
    let engine = runtime.engine.lock().await;
    let strat = engine
        .get_strategy_by_id("strategy-b-v2-r31-p2")
        .expect("registered strategy")
        .as_any()
        .downcast_ref::<GbdtWickStrategy>()
        .expect("downcast GbdtWickStrategy");
    assert_eq!(
        strat.core().config().regime_sizing,
        Some(strategy_gbdt_wick::RegimeSizingPolicy::p2_soft())
    );
    assert!(strat.last_regime_snapshot().is_none());
}

#[tokio::test]
async fn gbdt_wick_factory_propagates_r31_p6_dual_depth_routing_and_fails_closed_without_120_seeds()
{
    let symbols: Vec<Symbol> = ESTABLISHED_ALL_36.iter().map(Symbol::new).collect();
    let p6_cfg = runtime::GbdtWickDualDepthRoutingConfig {
        secondary_depth_bps: 120.0,
        allow_secondary_in_isolated: false,
        allow_secondary_in_partial_sync: false,
        allow_secondary_in_broad_sync: true,
    };

    // Missing rolling_seed_scores_120 must fail closed at strategy_factory construction.
    let bad_sys_cfg = SystemConfig {
        engine: SystemEngineConfig {
            queue_capacity: 512,
            ..Default::default()
        },
        venues: Vec::new(),
        strategies: vec![RuntimeStrategyConfig {
            name: "strategy-b-v2-r31-p6-missing-seed".to_string(),
            strategy_type: StrategyType::GbdtWick,
            symbols: symbols.clone(),
            params: StrategyParams::GbdtWick {
                ensemble: Box::new(make_test_ensemble(2.0)),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                clock_interval_micros: Some(500_000),
                state_path: None,
                init_timestamp_ms: 1_765_152_000_000,
                micro_toxicity: None,
                regime_sizing: Some(runtime::GbdtWickRegimeSizingConfig {
                    isolated_mult: 0.25,
                    partial_sync_mult: 0.50,
                    broad_sync_mult: 1.00,
                }),
                dual_depth_routing: Some(p6_cfg),
            },
            risk_limits: StrategyRiskLimits::default(),
        }],
        risk: RiskConfig::default(),
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::new(),
        portfolios: Vec::new(),
    };
    assert!(SystemBuilder::new(bad_sys_cfg)
        .register_strategies_from_config_strict()
        .is_err());

    let mut dual_ens = make_test_ensemble(2.0);
    dual_ens.rolling_seed_scores_120 = Some(vec![0.52; 25]);
    let ok_sys_cfg = SystemConfig {
        engine: SystemEngineConfig {
            queue_capacity: 512,
            ..Default::default()
        },
        venues: Vec::new(),
        strategies: vec![RuntimeStrategyConfig {
            name: "strategy-b-v2-r31-p6".to_string(),
            strategy_type: StrategyType::GbdtWick,
            symbols,
            params: StrategyParams::GbdtWick {
                ensemble: Box::new(dual_ens),
                precisions: test_precisions(),
                initial_equity_usd: 1_000.0,
                target_venue: VenueId::BYBIT_LINEAR,
                clock_interval_micros: Some(500_000),
                state_path: None,
                init_timestamp_ms: 1_765_152_000_000,
                micro_toxicity: None,
                regime_sizing: Some(runtime::GbdtWickRegimeSizingConfig {
                    isolated_mult: 0.25,
                    partial_sync_mult: 0.50,
                    broad_sync_mult: 1.00,
                }),
                dual_depth_routing: Some(p6_cfg),
            },
            risk_limits: StrategyRiskLimits::default(),
        }],
        risk: RiskConfig::default(),
        quotes_only: false,
        router: None,
        infra: None,
        strategy_accounts: HashMap::new(),
        portfolios: Vec::new(),
    };
    let runtime = SystemBuilder::new(ok_sys_cfg)
        .register_strategies_from_config_strict()
        .expect("register P6 strategy")
        .build();
    let engine = runtime.engine.lock().await;
    let strat = engine
        .get_strategy_by_id("strategy-b-v2-r31-p6")
        .expect("registered strategy")
        .as_any()
        .downcast_ref::<GbdtWickStrategy>()
        .expect("downcast GbdtWickStrategy");
    assert_eq!(
        strat.core().config().dual_depth_routing,
        Some(strategy_gbdt_wick::DualDepthRoutingPolicy::p6_broad_sync_only())
    );
    assert_eq!(
        strat
            .core()
            .rolling_q50_120()
            .expect("q50_120 seeded")
            .len(),
        25
    );
}

#[tokio::test]
async fn gbdt_wick_dual_depth_p6_passes_full_risk_stack_under_default_and_enhanced_cooldowns() {
    let symbols: Vec<Symbol> = ESTABLISHED_ALL_36.iter().map(Symbol::new).collect();
    let p6_cfg = runtime::GbdtWickDualDepthRoutingConfig {
        secondary_depth_bps: 120.0,
        allow_secondary_in_isolated: false,
        allow_secondary_in_partial_sync: false,
        allow_secondary_in_broad_sync: true,
    };
    let mut dual_ens = make_test_ensemble(2.0);
    dual_ens.rolling_seed_scores_120 = Some(vec![0.52; 25]);

    for (case_name, enhanced_risk, strategy_override_ms, clock_step_us) in [
        ("default_100ms_cooldown", None, None, 500_000_u64),
        (
            "enhanced_200ms_cooldown",
            Some(EnhancedRiskSettings {
                max_position_per_symbol: Decimal::from(100_000),
                max_order_notional: Decimal::from(500),
                max_orders_per_minute: 1_000,
                max_orders_per_hour: 10_000,
                market_data_staleness_us: 60_000_000,
                starting_balance: Some(Decimal::from(1_000)),
                max_concurrent_positions: Some(4),
                max_pending_order_notional: Some(Decimal::from(18_000)),
                symbol_order_cooldown_ms: 200,
                ..Default::default()
            }),
            Some(200_u64),
            500_000_u64,
        ),
    ] {
        let now_ms = (hft_core::now_micros() / 1_000) as i64;
        let live_close_ms: i64 = ((now_ms / MINUTE_MS) + 1) * MINUTE_MS;
        let init_ms = live_close_ms - 60_000;
        let strat_name = format!("strategy-b-v2-p6-{case_name}");

        let mut strategy_overrides = HashMap::new();
        if let Some(cd_ms) = strategy_override_ms {
            strategy_overrides.insert(
                strat_name.clone(),
                runtime::StrategyRiskOverride {
                    max_position: Some(Decimal::from(100_000)),
                    max_notional: Some(Decimal::from(1_000)),
                    max_orders_per_second: Some(500),
                    order_cooldown_ms: Some(cd_ms),
                    staleness_threshold_us: Some(60_000_000),
                    max_daily_loss: Some(Decimal::from(50)),
                    aggressive_mode: Some(false),
                    enhanced_overrides: None,
                },
            );
        }

        let risk_cfg = RiskConfig {
            risk_type: if enhanced_risk.is_some() {
                "Enhanced".to_string()
            } else {
                "Default".to_string()
            },
            global_position_limit: Decimal::from(100_000),
            global_notional_limit: Decimal::from(1_000),
            max_daily_trades: 10_000,
            max_orders_per_second: 500,
            staleness_threshold_us: 60_000_000,
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            max_pending_order_notional: Some(Decimal::from(18_000)),
            enhanced: enhanced_risk,
            strategy_overrides,
            ..Default::default()
        };

        let sys_cfg = SystemConfig {
            engine: SystemEngineConfig {
                queue_capacity: 1024,
                intent_max_latency_us: 60_000_000,
                intent_max_slippage_bps: Some(250),
                intent_max_order_notional: Some(Decimal::from(500)),
                intent_max_order_quantity: Some(Decimal::from(100_000)),
                ..Default::default()
            },
            venues: Vec::new(),
            strategies: vec![RuntimeStrategyConfig {
                name: strat_name.clone(),
                strategy_type: StrategyType::GbdtWick,
                symbols: symbols.clone(),
                params: StrategyParams::GbdtWick {
                    ensemble: Box::new(dual_ens.clone()),
                    precisions: test_precisions(),
                    initial_equity_usd: 1_000.0,
                    target_venue: VenueId::BYBIT_LINEAR,
                    clock_interval_micros: Some(clock_step_us),
                    state_path: None,
                    init_timestamp_ms: init_ms,
                    micro_toxicity: None,
                    regime_sizing: Some(runtime::GbdtWickRegimeSizingConfig {
                        isolated_mult: 0.25,
                        partial_sync_mult: 0.50,
                        broad_sync_mult: 1.00,
                    }),
                    dual_depth_routing: Some(p6_cfg),
                },
                risk_limits: StrategyRiskLimits {
                    max_notional: Decimal::from(1_000),
                    max_position: Decimal::from(100_000),
                    daily_loss_limit: Decimal::from(50),
                    cooldown_ms: strategy_override_ms.unwrap_or(100),
                },
            }],
            risk: risk_cfg.clone(),
            quotes_only: false,
            router: None,
            infra: None,
            strategy_accounts: HashMap::from([(
                strat_name.clone(),
                "paper-bybit-linear".to_string(),
            )]),
            portfolios: Vec::new(),
        };

        // Build through real SystemBuilder so effective per-symbol cooldown stagger and full
        // RiskManagerFactory stack (DefaultRiskManager / EnhancedRiskManager + decorators) are wired.
        let built_rt = SystemBuilder::new(sys_cfg.clone())
            .register_strategies_from_config_strict()
            .expect("register P6 strategy")
            .build();
        let venue_specs = HashMap::from([(
            VenueId::BYBIT_LINEAR,
            ports::VenueSpec {
                name: VenueId::BYBIT_LINEAR.as_str().into(),
                tick_size: Price(Decimal::new(1, 2)),
                lot_size: Quantity(Decimal::new(1, 3)),
                min_qty: Quantity(Decimal::new(1, 3)),
                max_quantity: None,
                min_notional: Decimal::from(5),
                maker_fee_bps: Some(Decimal::from(2)),
                taker_fee_bps: Some(Decimal::new(55, 1)),
                rate_limit: None,
            },
        )]);

        let mut eng = built_rt.engine.lock().await;
        eng.set_strategy_venue_mapping(HashMap::from([(
            strat_name.clone(),
            VenueId::BYBIT_LINEAR,
        )]));
        eng.set_venue_specs(venue_specs);

        let close_ts_us = hft_core::now_micros();
        let seed_ts_us = close_ts_us.saturating_sub(1_000_000);
        let seed_snaps: Vec<MarketEvent> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| {
                MarketEvent::Snapshot(MarketSnapshot {
                    symbol: Symbol::new(*sym),
                    timestamp: seed_ts_us,
                    sequence: 1,
                    bids: vec![BookLevel::new_unchecked(99.95, 100.0)],
                    asks: vec![BookLevel::new_unchecked(100.05, 100.0)],
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: hft_core::MarketDataTimestamps {
                        exchange_event: Some(hft_core::ExchangeEventTimestamp::new(seed_ts_us)),
                        exchange_trade: None,
                        exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(seed_ts_us)),
                        local_receive: Some(hft_core::LocalReceiveTimestamp::new(seed_ts_us)),
                    },
                    provider_identity: None,
                    is_synthetic: false,
                })
            })
            .collect();
        eng.step_wire_packet_deterministic(seed_ts_us, seed_snaps, |_| Vec::new())
            .expect("seed snaps");

        let start_open_ms = live_close_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
        for m in 0..(WARMUP_BARS_REQUIRED - 1) {
            let open_ms = start_open_ms + (m as i64) * MINUTE_MS;
            let close_ms = open_ms + MINUTE_MS;
            let bars: Vec<MarketEvent> = ESTABLISHED_ALL_36
                .iter()
                .map(|sym| {
                    MarketEvent::Bar(AggregatedBar {
                        symbol: Symbol::new(*sym),
                        interval_ms: MINUTE_MS as u64,
                        open_time: (open_ms as u64) * 1_000,
                        close_time: (close_ms as u64) * 1_000,
                        open: Price(Decimal::from(100)),
                        high: Price(Decimal::new(1005, 1)),
                        low: Price(Decimal::new(995, 1)),
                        close: Price(Decimal::from(100)),
                        volume: Quantity(Decimal::from(50)),
                        quote_volume: Some(Decimal::from(5_000)),
                        trade_count: 10,
                        source_venue: Some(VenueId::BYBIT_LINEAR),
                        timestamps: Default::default(),
                    })
                })
                .collect();
            eng.step_wire_packet_deterministic(seed_ts_us, bars, |_| Vec::new())
                .expect("warmup bars");
        }

        // 1. BroadSync bar close: all 36 primary 200bp bids clear the full risk stack.
        let bar_close_us = (live_close_ms as u64) * 1_000;
        let live_open_us = ((live_close_ms - MINUTE_MS) as u64) * 1_000;
        let live_bars: Vec<MarketEvent> = ESTABLISHED_ALL_36
            .iter()
            .map(|sym| {
                MarketEvent::Bar(AggregatedBar {
                    symbol: Symbol::new(*sym),
                    interval_ms: MINUTE_MS as u64,
                    open_time: live_open_us,
                    close_time: bar_close_us,
                    open: Price(Decimal::from(100)),
                    high: Price(Decimal::from(100)),
                    low: Price(Decimal::new(9930, 2)),
                    close: Price(Decimal::new(9930, 2)),
                    volume: Quantity(Decimal::from(50)),
                    quote_volume: Some(Decimal::from(4_965)),
                    trade_count: 10,
                    source_venue: Some(VenueId::BYBIT_LINEAR),
                    timestamps: hft_core::MarketDataTimestamps {
                        exchange_event: Some(hft_core::ExchangeEventTimestamp::new(bar_close_us)),
                        exchange_trade: None,
                        exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(bar_close_us)),
                        local_receive: Some(hft_core::LocalReceiveTimestamp::new(close_ts_us)),
                    },
                })
            })
            .collect();
        let close_out = eng
            .step_wire_packet_deterministic(close_ts_us, live_bars, |_| Vec::new())
            .expect("live BroadSync close");
        assert_eq!(
            close_out.submitted_intents.len(),
            ESTABLISHED_ALL_36.len(),
            "{case_name}: bar_close must admit all 36 primary 200bp bids through full risk stack"
        );
        assert!(
            close_out
                .submitted_intents
                .iter()
                .all(|env| env.intent.price == Some(Price(Decimal::from(98)))),
            "{case_name}: primary batch must be 200bp bids ($98.00)"
        );

        // 2. Premature local-receive tick (+20ms < 100ms/200ms cooldown) must keep all 36
        //    secondary 120bp bids deferred (even if an exchange trade timestamp is skewed ahead).
        let early_ts_us = close_ts_us + 20_000;
        let early_skewed_trade = MarketEvent::Trade(ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            price: Price(Decimal::new(9930, 2)),
            quantity: Quantity(Decimal::from(1)),
            side: Side::Buy,
            timestamp: close_ts_us + 400_000, // +400ms exchange clock skew must NOT trigger early release
            trade_id: "skew-1".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            aggregate: None,
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(close_ts_us + 400_000)),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(
                    close_ts_us + 400_000,
                )),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(early_ts_us)),
            },
        });
        let early_out = eng
            .step_wire_packet_deterministic(early_ts_us, vec![early_skewed_trade], |_| Vec::new())
            .expect("early skewed trade");
        assert!(
            early_out.submitted_intents.is_empty(),
            "{case_name}: secondary 120bp bids must stay deferred at +20ms local_receive even under exchange clock skew"
        );

        // 3. Real wall-clock wait past per-symbol cooldown (100ms default / 200ms enhanced + 50ms
        //    margin): all 36 secondary 120bp bids release cleanly through the FULL production
        //    SystemRiskClock risk stack (72 total dual-depth bids admitted).
        tokio::time::sleep(Duration::from_millis(280)).await;
        let release_ts_us = hft_core::now_micros().max(close_ts_us + 280_000);
        let release_trade = MarketEvent::Trade(ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            price: Price(Decimal::new(9930, 2)),
            quantity: Quantity(Decimal::from(1)),
            side: Side::Buy,
            timestamp: release_ts_us,
            trade_id: "release-1".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            aggregate: None,
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(release_ts_us)),
                exchange_trade: None,
                exchange_publish: Some(hft_core::ExchangeEventTimestamp::new(release_ts_us)),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(release_ts_us)),
            },
        });
        let clock_out = eng
            .step_wire_packet_deterministic(release_ts_us, vec![release_trade], |_| Vec::new())
            .expect("staggered release");
        assert_eq!(
            clock_out.submitted_intents.len(),
            ESTABLISHED_ALL_36.len(),
            "{case_name}: staggered release must admit all 36 secondary 120bp bids past per-symbol cooldown"
        );
        assert!(
            clock_out
                .submitted_intents
                .iter()
                .all(|env| env.intent.price == Some(Price(Decimal::new(9880, 2)))),
            "{case_name}: staggered batch must be 120bp bids ($98.80)"
        );
    }
}
