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
async fn system_builder_rate_budget_preserves_charged_quota_on_both_spawn_paths() {
    for product in [ProductType::Spot, ProductType::Futures, ProductType::Perp] {
        for routed in [false, true] {
            for quotas in [(2, 3), (3, 2)] {
                check_system_builder_rate_budget(product, routed, Some(quotas), true).await;
            }
        }
    }
}

#[tokio::test]
async fn system_builder_rate_budget_missing_bindings_fail_closed() {
    for product in [ProductType::Spot, ProductType::Futures, ProductType::Perp] {
        for routed in [false, true] {
            check_system_builder_rate_budget(product, routed, None, false).await;
            check_system_builder_rate_budget(product, routed, None, true).await;
            check_system_builder_rate_budget(product, routed, Some((2, 2)), false).await;
        }
    }
}

#[cfg(feature = "strategy-formula")]
#[test]
fn frozen_model_factory_uses_the_native_clocked_strategy_actor() {
    let program = serde_json::from_value(serde_json::json!({
        "schema_version": "monday.frozen_factor_model.v1",
        "venue": "bitget", "market": "usdm", "symbol": "BTCUSDT",
        "observation_frequency_millis": 1000, "label_horizon_buckets": 5,
        "factors": [{"ast": hft_factor_dsl::FactorAst::Terminal(
            hft_factor_dsl::FactorTerminal::Field("book_imbalance".into())), "negative": false}],
        "model": {"model_kind": "ridge", "intercept": 0.0, "means": [0.0], "scales": [1.0], "coefficients": [1.0]},
        "decision_policy": {"schema_version": "cex-supervised-decision-policy-v2", "round_trip_cost_multiplier": 0.0,
            "sizing_rule": "prediction_identity", "max_abs_position": 1.0},
        "base_costs": {"one_way_cost_bps": 2.5, "funding_bps": 0.0}, "cross_spread": false,
    })).unwrap();
    let config = RuntimeStrategyConfig {
        name: "frozen-model-test".into(),
        strategy_type: StrategyType::FrozenModel,
        symbols: vec![Symbol::new("BTCUSDT")],
        risk_limits: StrategyRiskLimits::default(),
        params: StrategyParams::FrozenModel {
            program: Box::new(program),
            max_order_notional: Decimal::from(50),
            execution_contract: FormulaExecutionContract {
                venue: VenueId::BITGET,
                cross_spread: false,
                venue_spec: ports::VenueSpec {
                    name: "BITGET".into(),
                    tick_size: Price(Decimal::ONE),
                    lot_size: Quantity(Decimal::new(1, 2)),
                    min_qty: Quantity(Decimal::new(1, 2)),
                    min_notional: Decimal::from(5),
                    max_quantity: None,
                    maker_fee_bps: None,
                    taker_fee_bps: None,
                    rate_limit: None,
                },
            },
        },
    };
    let mut strategies =
        super::strategy_factory::create_strategy_instances_from_config_with_risk(&config, None)
            .unwrap();
    assert_eq!(strategies.len(), 1);
    let account = ports::AccountView::default();
    assert!(strategies[0]
        .on_market_event(
            &MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: 1_000_000,
                bids: vec![BookLevel::new_unchecked(99.0, 3.0)],
                asks: vec![BookLevel::new_unchecked(101.0, 1.0)],
                sequence: 1,
                source_venue: Some(VenueId::BITGET),
                timestamps: Default::default(),

                provider_identity: None,
                is_synthetic: false,
            }),
            &account
        )
        .is_empty());
    assert_eq!(strategies[0].clock_interval_micros(), Some(1_000_000));
    let orders = strategies[0].on_clock(1_000_000, &account);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].quantity.0, Decimal::new(25, 2));
    assert_eq!(orders[0].product_type, hft_core::ProductType::Perp);
}

#[tokio::test]
async fn simulated_execution_reads_the_builders_canonical_book() {
    let mut config = SystemConfig::default();
    // A wiring test tolerates scheduler jitter; production age gates are unchanged.
    config.engine.stale_us = 1_000_000;
    let runtime = SystemBuilder::new(config)
        .register_simulated_execution_client(VenueId::MOCK)
        .build();
    let mut clients = {
        let mut engine = runtime.engine.lock().await;
        let now = hft_core::now_micros();
        // Reproduce scheduling delay before ingestion under the parallel suite.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        engine
            .create_event_ingester_pair()
            .lock()
            .unwrap()
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("BTCUSDT"),
                timestamp: now,
                bids: vec![BookLevel::new_unchecked(99.0, 10.0)],
                asks: vec![BookLevel::new_unchecked(101.0, 10.0)],
                sequence: 1,
                source_venue: Some(VenueId::MOCK),
                timestamps: MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(now)),

                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        engine.take_execution_clients()
    };
    clients[0].connect().await.unwrap();
    let mut stream = clients[0].execution_stream().await.unwrap();
    let order_id = clients[0]
        .place_order(ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::ONE),
                order_type: OrderType::Market,
                price: None,
                time_in_force: TimeInForce::IOC,
                strategy_id: "paper-book-test".into(),
            },
            Some(VenueId::MOCK),
        ))
        .await
        .unwrap();
    let fill = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        use futures::StreamExt;
        while let Some(event) = stream.next().await {
            if let ExecutionEvent::Fill {
                order_id: filled,
                price,
                quantity,
                ..
            } = event.unwrap()
            {
                assert_eq!(filled, order_id);
                return (price, quantity);
            }
        }
        panic!("paper event stream ended before a fill");
    })
    .await
    .unwrap();
    assert_eq!(fill, (Price(Decimal::from(101)), Quantity(Decimal::ONE)));
    clients[0].disconnect().await.unwrap();
}

#[test]
fn builder_writes_verified_execution_limits_into_engine() {
    let mut config = SystemConfig::default();
    config.risk.global_position_limit = Decimal::from(10);
    config.risk.global_notional_limit = Decimal::from(1_000);
    config.risk.max_orders_per_second = 100;
    config.engine.queue_capacity = 16;
    config.engine.top_n = 5;
    config.engine.stale_us = 1_000_000;
    config.engine.intent_max_latency_us = 1_000_000;
    config.engine.intent_max_slippage_bps = Some(25);
    config.engine.intent_max_order_notional = Some(Decimal::from(50));
    config.engine.intent_max_order_quantity = Some(Decimal::new(5, 1));
    let runtime = SystemBuilder::new(config).build();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    let mut engine = runtime.engine.try_lock().expect("engine lock");
    engine.add_venue_spec(VenueId::MOCK, ports::VenueSpec::binance_spot());
    engine.set_execution_queues(engine_queues);

    let mut intent = ports::OrderIntent::crypto_spot(
        ports::OrderIntentSpec {
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity::from_f64(1.0).unwrap(),
            order_type: OrderType::Limit,
            price: Some(Price::from_f64(100.0).unwrap()),
            time_in_force: TimeInForce::GTC,
            strategy_id: "builder-limits".to_string(),
        },
        Some(VenueId::MOCK),
    );
    assert!(matches!(
        engine.submit_order_intent(intent.clone()),
        Err(HftError::Risk(_))
    ));

    intent.quantity = Quantity::from_f64(0.4).unwrap();
    assert!(
        engine.submit_order_intent(intent.clone()).is_err(),
        "a smaller order still needs a trusted quote"
    );
    let now = hft_core::now_micros();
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
            source_venue: Some(VenueId::MOCK),
            timestamps: hft_core::MarketDataTimestamps::local_only(
                hft_core::LocalReceiveTimestamp::new(now),
            ),

            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();
    engine
        .submit_order_intent(intent)
        .expect("order below configured notional limit");
    let envelopes = worker_queues.receive_envelopes();
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].lifecycle.max_slippage_bps, Some(25));
    assert_eq!(
        envelopes[0].lifecycle.max_order_notional,
        Some(Decimal::from(50))
    );
    assert_eq!(
        envelopes[0].lifecycle.max_order_quantity,
        Some(Decimal::new(5, 1))
    );
}

#[cfg(not(feature = "adapter-binance-data"))]
#[test]
fn missing_market_data_feature_rejects_strict_quotes_registration() {
    let config = SystemConfig {
        quotes_only: true,
        venues: vec![live_venue_config()],
        ..Default::default()
    };
    let Err(error) = SystemBuilder::new(config).auto_register_adapters_strict() else {
        panic!("strict startup accepted a Binance quote plan without its data feature");
    };
    assert!(error.to_string().contains("adapter-binance-data"));
}

#[test]
fn unsupported_market_data_rejects_strict_quotes_registration() {
    let mut venue = live_venue_config();
    venue.name = "hyperliquid-quotes".into();
    venue.venue_type = VenueType::Hyperliquid;
    venue.symbol_catalog = vec![InstrumentId::new("BTCUSDT@HYPERLIQUID")];
    let config = SystemConfig {
        quotes_only: true,
        venues: vec![venue],
        ..Default::default()
    };
    let Err(error) = SystemBuilder::new(config).auto_register_adapters_strict() else {
        panic!("strict startup accepted an unimplemented Hyperliquid market stream");
    };
    assert!(error.to_string().contains("hyperliquid-quotes"));
    assert!(error.to_string().contains("not implemented"));
}

#[cfg(feature = "adapter-binance-data")]
#[test]
fn compiled_market_data_quotes_do_not_require_execution() {
    let config = SystemConfig {
        quotes_only: true,
        venues: vec![live_venue_config()],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .auto_register_adapters_strict()
        .expect("compiled Binance quote plans are available without execution");
    assert_eq!(builder.market_stream_plans.len(), 1);
    assert!(builder.execution_clients.is_empty());
}

#[test]
#[serial_test::serial]
fn market_data_intent_ignores_v2_catalog_endpoints_for_account_control() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("venues.yaml");
    std::fs::write(
        &catalog,
        "venues:\n  - venue_id: BINANCE\n    name: Binance\n    ws_public_endpoint: wss://stream.binance.com:9443/ws\n",
    )
    .unwrap();
    let previous = std::env::var_os("HFT_VENUE_CATALOG");
    std::env::set_var("HFT_VENUE_CATALOG", &catalog);
    let loaded = super::config_loader::load_config_from_str(
        "schema_version: v2\nengine:\n  queue_capacity: 1024\n  stale_us: 5000\n  top_n: 10\nvenues:\n  - name: binance\n    venue_type: BINANCE\n    execution_mode: Paper\n    simulate_execution: true\n    symbol_catalog: [BTCUSDT@BINANCE]\nstrategies: []\nrisk:\n  risk_type: Default\n  global_position_limit: 0\n  global_notional_limit: 0\n  max_daily_trades: 0\n  max_orders_per_second: 0\n  staleness_threshold_us: 5000\n",
    );
    match previous {
        Some(value) => std::env::set_var("HFT_VENUE_CATALOG", value),
        None => std::env::remove_var("HFT_VENUE_CATALOG"),
    }
    let config = loaded.expect("actual v2 account config loads");
    assert!(config.venues[0].ws_public.is_some());
    let builder = SystemBuilder::new(config).register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert!(builder.market_stream_plans.is_empty());
}

#[test]
fn market_data_intent_includes_manually_registered_strategy_ids() {
    let mut venue = live_venue_config();
    venue.account_id = Some("binance-account".into());
    let config = SystemConfig {
        venues: vec![venue],
        strategy_accounts: HashMap::from([(
            "manual-market-plan:BTCUSDT".into(),
            "binance-account".into(),
        )]),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert_eq!(builder.market_stream_plans.len(), 1);
    assert_eq!(builder.market_stream_plans[0].0, VenueType::Binance);
}

#[test]
fn market_data_intent_keeps_unrelated_venue_control_only() {
    let mut binance = live_venue_config();
    binance.account_id = Some("binance-account".into());
    let mut bybit = live_venue_config();
    bybit.name = "bybit-control".into();
    bybit.account_id = Some("bybit-account".into());
    bybit.venue_type = VenueType::Bybit;
    bybit.symbol_catalog.clear();
    let strategy = configured_strategy();
    let config = SystemConfig {
        venues: vec![binance, bybit],
        strategy_accounts: HashMap::from([(
            format!("{}:BTCUSDT", strategy.name),
            "binance-account".into(),
        )]),
        strategies: vec![strategy],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config).register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert_eq!(builder.market_stream_plans.len(), 1);
    assert_eq!(builder.market_stream_plans[0].0, VenueType::Binance);
}

#[test]
fn market_data_scope_rejects_account_and_actual_instance_route_conflict() {
    let mut binance = live_venue_config();
    binance.account_id = Some("binance-account".into());
    let mut bybit = binance.clone();
    bybit.name = "bybit-control".into();
    bybit.account_id = Some("bybit-account".into());
    bybit.venue_type = VenueType::Bybit;
    let config = SystemConfig {
        venues: vec![binance, bybit],
        strategy_accounts: HashMap::from([(
            "manual-market-plan:BTCUSDT".into(),
            "binance-account".into(),
        )]),
        router: Some(ports::RouterConfig::StrategyMap {
            strategy_venues: HashMap::from([("manual-market-plan:BTCUSDT".into(), "BYBIT".into())]),
            default_venue: "BINANCE".into(),
        }),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
}

#[test]
fn market_data_scope_rejects_unrelated_manual_plan_for_typed_strategy() {
    let mut first = live_venue_config();
    first.account_id = Some("binance-first".into());
    let mut second = first.clone();
    second.name = "binance-second".into();
    second.account_id = Some("binance-second".into());
    let strategy = RuntimeStrategyConfig {
        name: "typed-binance".into(),
        strategy_type: StrategyType::Formula,
        symbols: vec![Symbol::new("BTCUSDT")],
        params: StrategyParams::Formula {
            ast: hft_factor_dsl::FactorAst::Terminal(hft_factor_dsl::FactorTerminal::Field(
                "book_imbalance".into(),
            )),
            max_order_notional: Decimal::ONE,
            signal_threshold: 0.0,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: Some(FormulaExecutionContract {
                venue: VenueId::BINANCE,
                venue_spec: ports::VenueSpec::default(),
                cross_spread: false,
            }),
        },
        risk_limits: StrategyRiskLimits::default(),
    };
    let config = SystemConfig {
        venues: vec![first, second],
        strategies: vec![strategy],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_market_stream_plan(
            VenueType::Bitget,
            "unrelated-bitget".into(),
            vec![Symbol::new("BTCUSDT")],
        )
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
}

#[test]
fn subscription_followup_keeps_distinct_instance_catalogs() {
    let mut btc = live_venue_config();
    btc.name = "binance-btc".into();
    btc.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BINANCE")];
    let mut eth = btc.clone();
    eth.name = "binance-eth".into();
    eth.symbol_catalog = vec![InstrumentId::new("ETHUSDT@BINANCE")];
    let config = SystemConfig {
        quotes_only: true,
        venues: vec![btc, eth],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config).register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert_eq!(builder.market_stream_plans.len(), 2);
    assert_eq!(
        builder.market_stream_plans[0].2[0].symbol,
        Symbol::new("BTCUSDT")
    );
    assert_eq!(
        builder.market_stream_plans[1].2[0].symbol,
        Symbol::new("ETHUSDT")
    );
}

#[test]
fn subscription_followup_rejects_undeclared_account_name() {
    let mut binance = live_venue_config();
    binance.name = "name-is-not-an-account".into();
    binance.account_id = None;
    let config = SystemConfig {
        venues: vec![binance],
        strategy_accounts: HashMap::from([(
            "manual-market-plan:BTCUSDT".into(),
            "name-is-not-an-account".into(),
        )]),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
}

#[test]
fn subscription_followup_plans_every_explicit_round_robin_target() {
    let mut binance = live_venue_config();
    binance.name = "binance".into();
    let mut bitget = binance.clone();
    bitget.name = "bitget".into();
    bitget.venue_type = VenueType::Bitget;
    bitget.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BITGET")];
    let config = SystemConfig {
        venues: vec![binance, bitget],
        router: Some(ports::RouterConfig::RoundRobin {
            venues: vec!["BINANCE".into(), "BITGET".into()],
        }),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert_eq!(builder.market_stream_plans.len(), 2);
    assert!(builder
        .market_stream_plans
        .iter()
        .any(|p| p.0 == VenueType::Binance));
    assert!(builder
        .market_stream_plans
        .iter()
        .any(|p| p.0 == VenueType::Bitget));
}

#[test]
fn subscription_followup_clears_error_after_manual_plan_repairs_scope() {
    let mut binance = live_venue_config();
    binance.name = "binance".into();
    let mut bitget = binance.clone();
    bitget.name = "bitget-control".into();
    bitget.venue_type = VenueType::Bitget;
    let config = SystemConfig {
        venues: vec![binance, bitget],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
    let builder = builder
        .register_market_stream_plan(
            VenueType::Binance,
            "binance".into(),
            vec![Symbol::new("BTCUSDT")],
        )
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_none());
    assert_eq!(builder.market_stream_plans.len(), 1);
}

#[test]
fn subscription_followup_rejects_requested_prediction_target_without_quote_inputs() {
    let mut binance = live_venue_config();
    binance.name = "binance".into();
    let mut prediction = binance.clone();
    prediction.name = "prediction".into();
    prediction.venue_type = VenueType::BinancePrediction;
    prediction.symbol_catalog.clear();
    prediction.data_config = None;
    let config = SystemConfig {
        venues: vec![binance, prediction],
        router: Some(ports::RouterConfig::RoundRobin {
            venues: vec!["BINANCE".into(), "BINANCE_PREDICTION".into()],
        }),
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .register_strategy(MarketPlanTestStrategy)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
}

#[test]
fn requested_target_catalog_must_cover_each_strategy_before_sharding() {
    for account_bound in [false, true] {
        let mut binance = live_venue_config();
        binance.name = "binance".into();
        binance.symbol_catalog = vec![InstrumentId::new("BTCUSDT@BINANCE")];
        let mut bitget = binance.clone();
        bitget.name = "bitget".into();
        bitget.venue_type = VenueType::Bitget;
        bitget.account_id = Some("bitget-account".into());
        bitget.symbol_catalog = vec![InstrumentId::new("ETHUSDT@BITGET")];
        let strategy = configured_strategy();
        let mut config = SystemConfig {
            venues: vec![binance, bitget],
            strategies: vec![strategy.clone()],
            router: Some(ports::RouterConfig::RoundRobin {
                venues: vec!["BINANCE".into(), "BITGET".into()],
            }),
            ..Default::default()
        };
        if account_bound {
            config
                .strategy_accounts
                .insert(strategy.name.clone(), "bitget-account".into());
        }
        let builder = SystemBuilder::new(config)
            .register_market_stream_plan(
                VenueType::Binance,
                "binance".into(),
                vec![Symbol::new("BTCUSDT")],
            )
            .with_sharding(crate::ShardConfig::new(
                0,
                2,
                crate::ShardStrategy::SymbolHash,
            ))
            .register_market_streams_from_config();
        assert!(
            builder.market_data_planning_error.is_some(),
            "account_bound={account_bound}"
        );
    }
}

#[test]
fn requested_quote_validation_rejects_foreign_catalog_before_empty_shard() {
    let mut venue = live_venue_config();
    venue.name = "prediction".into();
    venue.venue_type = VenueType::BinancePrediction;
    venue.symbol_catalog = vec![InstrumentId::new("112233@BINANCE")];
    venue.data_config = Some(
        serde_yaml::from_str("outcomes:\n  - token_id: '112233'\n    market_id: 1\n").unwrap(),
    );
    let shard = (0..2)
        .map(|i| crate::ShardConfig::new(i, 2, crate::ShardStrategy::SymbolHash))
        .find(|s| !s.should_handle(&BaseSymbol::from("112233"), &VenueId::BINANCE))
        .unwrap();
    let config = SystemConfig {
        quotes_only: true,
        venues: vec![venue],
        ..Default::default()
    };
    let builder = SystemBuilder::new(config)
        .with_sharding(shard)
        .register_market_streams_from_config();
    assert!(builder.market_data_planning_error.is_some());
}

#[test]
fn requested_quote_validation_checks_outcome_coverage_before_empty_shard() {
    for yaml in ["{}", "outcomes:\n  - token_id: 'other'\n    market_id: 1\n"] {
        let mut venue = live_venue_config();
        venue.name = "prediction".into();
        venue.venue_type = VenueType::BinancePrediction;
        venue.symbol_catalog = vec![InstrumentId::new("112233@BINANCE_PREDICTION")];
        venue.data_config = Some(serde_yaml::from_str(yaml).unwrap());
        let shard = (0..2)
            .map(|i| crate::ShardConfig::new(i, 2, crate::ShardStrategy::SymbolHash))
            .find(|s| !s.should_handle(&BaseSymbol::from("112233"), &VenueId::BINANCE_PREDICTION))
            .unwrap();
        let config = SystemConfig {
            quotes_only: true,
            venues: vec![venue],
            ..Default::default()
        };
        let builder = SystemBuilder::new(config)
            .with_sharding(shard)
            .register_market_streams_from_config();
        assert!(builder.market_data_planning_error.is_some());
    }
}

#[test]
fn simulated_execution_selectivity_telemetry_is_shared_with_engine_telemetry() {
    let runtime = SystemBuilder::new(SystemConfig::default())
        .register_simulated_trade_through_execution_client(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
            Some(AccountId("bybit_linear_paper".to_string())),
        )
        .build();

    assert_eq!(runtime.selectivity_telemetry().len(), 1);
    let sim_telemetry = &runtime.selectivity_telemetry()[0];
    let engine_telemetry = runtime.telemetry();
    assert!(Arc::ptr_eq(sim_telemetry, &engine_telemetry.selectivity));

    sim_telemetry
        .post_only_reject_count
        .fetch_add(4, std::sync::atomic::Ordering::Relaxed);
    sim_telemetry
        .missed_touch_queue_count
        .fetch_add(2, std::sync::atomic::Ordering::Relaxed);

    let snap = engine_telemetry.snapshot();
    assert_eq!(snap.selectivity.post_only_reject_count, 4);
    assert_eq!(snap.selectivity.missed_touch_queue_count, 2);
}
