use async_trait::async_trait;
#[cfg(feature = "adapter-binance-data")]
use hft_core::HftError;
use hft_core::{
    AssetClass, HftResult, InstrumentPrecision, LotQty, ProductType, RegulatoryProfile,
    RoundingMode, Symbol, TickPrice, TimeInForce, VenueId, VenueSymbol,
};
use ports::{BookLevel, MarketEvent, MarketSnapshot};
use runtime::{
    parse_binance_spot_exchange_info_precisions, BundlePrecisionExpectation,
    FormulaExecutionContract, RuntimeStrategyConfig, StartupPrecisionProvider,
    StrategyExecutionRequirements, StrategyParams, StrategyRiskLimits, StrategyType, SystemBuilder,
    SystemConfig, VenueCapabilities, VenueConfig, VenueType,
};
use rust_decimal::Decimal;
use shared_instrument::{InstrumentCatalog, InstrumentCatalogConfig, InstrumentMeta};
use std::collections::HashMap;
use std::sync::Arc;

struct StaticFixturePrecisionProvider {
    #[cfg_attr(not(feature = "adapter-bybit-data"), allow(dead_code))]
    bybit_linear_json: Option<String>,
    #[cfg_attr(not(feature = "adapter-binance-data"), allow(dead_code))]
    binance_usdm_json: Option<String>,
    binance_spot_json: Option<String>,
    direct: HashMap<(VenueId, String), InstrumentPrecision>,
}

#[async_trait]
impl StartupPrecisionProvider for StaticFixturePrecisionProvider {
    async fn fetch_precisions(
        &self,
        venue: VenueId,
        _rest_base_url: Option<&str>,
        symbols: &[Symbol],
    ) -> HftResult<Vec<(Symbol, InstrumentPrecision)>> {
        #[cfg(feature = "adapter-bybit-data")]
        if venue == VenueId::BYBIT_LINEAR {
            if let Some(body) = &self.bybit_linear_json {
                return adapter_bybit_data::parse_linear_instruments_info_precisions(body, symbols);
            }
        }
        #[cfg(feature = "adapter-binance-data")]
        if venue == VenueId::BINANCE_FUTURES {
            if let Some(body) = &self.binance_usdm_json {
                let parsed =
                    adapter_binance_data::parse_usdm_exchange_info_precisions(body, symbols)?;
                return parsed
                    .into_iter()
                    .map(|p| {
                        let sym = Symbol::new(&p.symbol);
                        let prec = p
                            .to_instrument_precision()
                            .map_err(|e| HftError::Parse(e.to_string()))?;
                        Ok((sym, prec))
                    })
                    .collect();
            }
        }
        if matches!(venue, VenueId::BINANCE | VenueId::BINANCE_SPOT) {
            if let Some(body) = &self.binance_spot_json {
                return parse_binance_spot_exchange_info_precisions(body, symbols);
            }
        }
        let mut out = Vec::new();
        for sym in symbols {
            if let Some(prec) = self.direct.get(&(venue, sym.as_str().to_string())) {
                out.push((sym.clone(), prec.clone()));
            }
        }
        Ok(out)
    }
}

fn paper_formula_config(
    venue_type: VenueType,
    inst_type: Option<&str>,
    symbol: &str,
    contract_venue: VenueId,
    tick_size: Decimal,
    lot_size: Decimal,
) -> SystemConfig {
    let mut cfg = SystemConfig::default();
    cfg.engine.reconcile_interval_ms = 0;
    cfg.quotes_only = true;
    cfg.venues.push(VenueConfig {
        name: "test-venue".to_string(),
        account_id: None,
        venue_type,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
        execution_mode: Some("Paper".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: inst_type.map(str::to_string),
        simulate_execution: true,
        symbol_catalog: Vec::new(),
        data_config: None,
        execution_config: None,
    });
    cfg.strategies.push(RuntimeStrategyConfig {
        name: "formula-startup-test".to_string(),
        strategy_type: StrategyType::Formula,
        symbols: vec![Symbol::new(symbol)],
        params: StrategyParams::Formula {
            ast: runtime::FactorAst::Terminal(runtime::FactorTerminal::Constant("0.0".to_string())),
            max_order_notional: Decimal::from(50),
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: Some(FormulaExecutionContract {
                venue: contract_venue,
                venue_spec: ports::VenueSpec {
                    name: contract_venue.as_str().to_string(),
                    tick_size: hft_core::Price(tick_size),
                    lot_size: hft_core::Quantity(lot_size),
                    min_qty: hft_core::Quantity(lot_size),
                    max_quantity: None,
                    min_notional: Decimal::from(5),
                    maker_fee_bps: None,
                    taker_fee_bps: None,
                    rate_limit: None,
                },
                cross_spread: false,
            }),
        },
        risk_limits: StrategyRiskLimits::default(),
    });
    cfg
}

#[tokio::test]
async fn startup_gate_registers_sub_micro_decimal_precision_into_canonical_book_and_ledger() {
    // Sub-$1e-6 tick (0.00000001 = 1e-8) loaded via InstrumentMeta YAML with zero f64 truncation.
    let yaml = r#"
venues: []
instruments:
  - symbol: SHIBUSDT
    venue: BYBIT_LINEAR
    base: SHIB
    quote: USDT
    asset_class: Crypto
    product_type: Perp
    tick_size: "0.00000001"
    lot_size: "1000"
    min_order_qty: "1000"
    min_notional_value: "5"
"#;
    let catalog_cfg: InstrumentCatalogConfig =
        serde_yaml::from_str(yaml).expect("sub-1e-6 YAML catalog parses");
    assert_eq!(catalog_cfg.instruments[0].tick_size, Decimal::new(1, 8));
    let catalog = InstrumentCatalog::new(catalog_cfg);

    let cfg = paper_formula_config(
        VenueType::Bybit,
        Some("linear"),
        "SHIBUSDT",
        VenueId::BYBIT_LINEAR,
        Decimal::new(1, 8),
        Decimal::from(1000),
    );
    let mut runtime = SystemBuilder::new(cfg)
        .with_instrument_catalog(catalog)
        .build();

    runtime.start().await.expect("startup gate passes");

    let report = runtime
        .startup_metadata_report()
        .expect("startup metadata report recorded");
    assert_eq!(report.registered_precisions.len(), 1);
    assert_eq!(report.registered_precisions[0].0, VenueId::BYBIT_LINEAR);
    assert_eq!(report.registered_precisions[0].1, Symbol::new("SHIBUSDT"));
    assert_eq!(
        report.registered_precisions[0].2.tick_size.exact(),
        Decimal::new(1, 8)
    );

    // Verify registration in BOTH CanonicalDepthBook (AggregationEngine) AND AccountLedger.
    {
        let mut engine = runtime.engine.lock().await;
        let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("SHIBUSDT"));
        let book_prec = engine
            .canonical_book_precision(&key)
            .expect("CanonicalDepthBook precision registered before feeds open")
            .clone();
        assert_eq!(book_prec.tick_size.exact(), Decimal::new(1, 8));
        assert_eq!(book_prec.tick_size.scale(), 8);
        assert_eq!(
            book_prec
                .quantize_price(Decimal::new(123, 8), RoundingMode::Exact)
                .unwrap(),
            TickPrice::from_ticks(123)
        );

        let ledger_inst = engine
            .ledger_instrument(&Symbol::new("SHIBUSDT"))
            .expect("AccountLedger instrument registered before feeds open");
        assert_eq!(ledger_inst.venue, VenueId::BYBIT_LINEAR);
        assert_eq!(ledger_inst.product_type, ProductType::Perp);
        assert_eq!(
            ledger_inst
                .precision
                .as_ref()
                .expect("ledger precision")
                .tick_size
                .exact(),
            Decimal::new(1, 8)
        );

        // Ingest a sub-$1e-6 snapshot and confirm exact decimal prices survive with zero truncation.
        let ingester = engine.create_event_ingester_pair();
        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Snapshot(MarketSnapshot {
                symbol: Symbol::new("SHIBUSDT"),
                timestamp: hft_core::now_micros(),
                bids: vec![BookLevel {
                    price: hft_core::Price(Decimal::new(123, 8)),
                    quantity: hft_core::Quantity(Decimal::from(1000)),
                }],
                asks: vec![BookLevel {
                    price: hft_core::Price(Decimal::new(124, 8)),
                    quantity: hft_core::Quantity(Decimal::from(1000)),
                }],
                sequence: 1,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: Default::default(),
                provider_identity: None,
                is_synthetic: false,
            }))
            .unwrap();
        engine.tick().unwrap();
        let view = engine.market_reader().load();
        let ob = view.get_orderbook(&key).expect("SHIBUSDT orderbook");
        assert_eq!(ob.bid_prices[0].0, Decimal::new(123, 8));
        assert_eq!(ob.ask_prices[0].0, Decimal::new(124, 8));
    }

    runtime.stop().await.expect("runtime stops cleanly");
}

#[tokio::test]
async fn startup_gate_rejects_invalid_and_mismatched_precisions_and_missing_live_precision() {
    // 1. Invalid zero / negative tick_size in InstrumentCatalog fails closed before feeds open.
    let bad_catalog = InstrumentCatalog::new(InstrumentCatalogConfig {
        venues: Vec::new(),
        instruments: vec![InstrumentMeta {
            symbol: Symbol::new("BADUSDT"),
            venue: VenueId::BYBIT_LINEAR,
            base: "BAD".into(),
            quote: "USDT".into(),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Perp,
            regulatory_profile: RegulatoryProfile::None,
            underlying_symbol: None,
            issuer: None,
            tick_size: Decimal::ZERO,
            lot_size: Decimal::new(1, 3),
            min_order_qty: None,
            min_notional_value: None,
            contract_multiplier: None,
            leverage: None,
            metadata: HashMap::new(),
        }],
    });
    let mut bad_cat_rt = SystemBuilder::new(SystemConfig {
        quotes_only: true,
        ..Default::default()
    })
    .with_instrument_catalog(bad_catalog)
    .build();
    let err = bad_cat_rt
        .start()
        .await
        .expect_err("zero tick_size in catalog must fail closed");
    assert!(err.to_string().contains("invalid precision"));
    assert!(bad_cat_rt.startup_metadata_report().is_none());

    // 2. Bundle vs authoritative provider tick_size mismatch fails closed before feeds open.
    let spot_json = r#"{
        "symbols": [{
            "symbol": "BTCUSDT",
            "status": "TRADING",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.01000000"},
                {"filterType": "LOT_SIZE", "stepSize": "0.00001000", "minQty": "0.00001000", "maxQty": "9000.0"},
                {"filterType": "NOTIONAL", "minNotional": "5.00000000"}
            ]
        }]
    }"#;
    let parsed_spot =
        parse_binance_spot_exchange_info_precisions(spot_json, &[Symbol::new("BTCUSDT")])
            .expect("spot parser succeeds");
    assert_eq!(parsed_spot[0].1.tick_size.exact(), Decimal::new(1, 2));
    assert_eq!(parsed_spot[0].1.min_order_lots, LotQty::from_lots(1));

    let provider = Arc::new(StaticFixturePrecisionProvider {
        bybit_linear_json: None,
        binance_usdm_json: None,
        binance_spot_json: Some(spot_json.to_string()),
        direct: HashMap::new(),
    });
    let mismatched_cfg = paper_formula_config(
        VenueType::Binance,
        Some("spot"),
        "BTCUSDT",
        VenueId::BINANCE,
        Decimal::new(1, 1), // 0.1 != exchange 0.01!
        Decimal::new(1, 5),
    );
    let mut mismatch_rt = SystemBuilder::new(mismatched_cfg)
        .with_startup_precision_provider(provider)
        .build();
    let err = mismatch_rt
        .start()
        .await
        .expect_err("bundle vs exchange tick_size mismatch must abort startup");
    assert!(err.to_string().contains("startup precision mismatch"));
    assert!(mismatch_rt.startup_metadata_report().is_none());

    // 3. Missing authoritative precision in real Live mode -> hard fail-closed startup abort.
    let mut live_cfg = SystemConfig::default();
    live_cfg.engine.reconcile_interval_ms = 0;
    live_cfg.venues.push(VenueConfig {
        name: "poly-live".to_string(),
        account_id: None,
        venue_type: VenueType::Polymarket,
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
    });
    live_cfg.strategies.push(RuntimeStrategyConfig {
        name: "live-missing-prec".to_string(),
        strategy_type: StrategyType::Formula,
        symbols: vec![Symbol::new("TOKEN-YES")],
        params: StrategyParams::Formula {
            ast: runtime::FactorAst::Terminal(runtime::FactorTerminal::Constant("0.0".to_string())),
            max_order_notional: Decimal::from(25),
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: None,
        },
        risk_limits: StrategyRiskLimits::default(),
    });
    let mut live_rt = SystemBuilder::new(live_cfg).build();
    let err = live_rt
        .start()
        .await
        .expect_err("missing precision in live mode must abort startup fail-closed");
    assert!(err
        .to_string()
        .contains("missing authoritative InstrumentPrecision"));
    assert!(live_rt.startup_metadata_report().is_none());

    // 4. Negative BundlePrecisionExpectation fails closed.
    let mut neg_bundle_rt = SystemBuilder::new(SystemConfig {
        quotes_only: true,
        ..Default::default()
    })
    .with_bundle_precision_expectations(vec![BundlePrecisionExpectation {
        venue: VenueId::BYBIT_LINEAR,
        symbol: Symbol::new("BTCUSDT"),
        tick_size: Decimal::from(-1),
        lot_size: Decimal::new(1, 3),
        min_order_qty: None,
        min_notional: None,
    }])
    .build();
    let err = neg_bundle_rt
        .start()
        .await
        .expect_err("negative bundle tick_size must fail closed");
    assert!(err.to_string().contains("invalid tick_size"));
}

#[tokio::test]
async fn startup_gate_rejects_unsupported_venue_execution_capabilities() {
    let cases = [
        (
            "polymarket-post-only",
            StrategyExecutionRequirements {
                strategy_name: "maker-poly".into(),
                venue: VenueId::POLYMARKET,
                required_tifs: vec![TimeInForce::PostOnly],
                requires_native_modify: false,
                requires_batch_orders: false,
                requires_cancel_all: true,
                requires_cancel_by_client_id: false,
                max_client_order_id_len: 32,
            },
            "unsupported TimeInForce PostOnly",
        ),
        (
            "binance-usdm-native-modify",
            StrategyExecutionRequirements {
                strategy_name: "amend-usdm".into(),
                venue: VenueId::BINANCE_FUTURES,
                required_tifs: vec![TimeInForce::PostOnly],
                requires_native_modify: true,
                requires_batch_orders: false,
                requires_cancel_all: true,
                requires_cancel_by_client_id: true,
                max_client_order_id_len: 36,
            },
            "native modify_order is unsupported",
        ),
        (
            "bybit-client-id-too-long",
            StrategyExecutionRequirements {
                strategy_name: "long-cid-bybit".into(),
                venue: VenueId::BYBIT_LINEAR,
                required_tifs: vec![TimeInForce::GTC],
                requires_native_modify: true,
                requires_batch_orders: true,
                requires_cancel_all: true,
                requires_cancel_by_client_id: true,
                max_client_order_id_len: 37,
            },
            "exceeds venue cap 36",
        ),
        (
            "polymarket-cancel-by-client-id",
            StrategyExecutionRequirements {
                strategy_name: "cid-cancel-poly".into(),
                venue: VenueId::POLYMARKET,
                required_tifs: vec![TimeInForce::GTC],
                requires_native_modify: false,
                requires_batch_orders: false,
                requires_cancel_all: true,
                requires_cancel_by_client_id: true,
                max_client_order_id_len: 32,
            },
            "cancel_by_client_id is unsupported",
        ),
        (
            "binance-spot-batch-orders",
            StrategyExecutionRequirements {
                strategy_name: "batch-spot".into(),
                venue: VenueId::BINANCE,
                required_tifs: vec![TimeInForce::GTC],
                requires_native_modify: false,
                requires_batch_orders: true,
                requires_cancel_all: true,
                requires_cancel_by_client_id: true,
                max_client_order_id_len: 36,
            },
            "batch orders is unsupported",
        ),
    ];

    for (label, req, expected_fragment) in cases {
        let mut rt = SystemBuilder::new(SystemConfig {
            quotes_only: true,
            ..Default::default()
        })
        .with_strategy_execution_requirements(vec![req])
        .build();
        let err = rt
            .start()
            .await
            .expect_err(&format!("case {label} must fail closed"));
        assert!(
            err.to_string().contains(expected_fragment),
            "case {label}: expected '{expected_fragment}' in '{err}'"
        );
        assert!(rt.startup_metadata_report().is_none());
    }
}

#[cfg(all(feature = "adapter-bybit-data", feature = "adapter-binance-data"))]
#[tokio::test]
async fn startup_gate_parses_bybit_linear_and_binance_usdm_exchange_info_fixtures() {
    let bybit_json = r#"{
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "category": "linear",
            "list": [{
                "symbol": "1000PEPEUSDT",
                "contractType": "LinearPerpetual",
                "status": "Trading",
                "priceFilter": {"tickSize": "0.0000001"},
                "lotSizeFilter": {"qtyStep": "100", "minOrderQty": "100", "minNotionalValue": "5"}
            }]
        }
    }"#;
    let binance_usdm_json = r#"{
        "symbols": [{
            "symbol": "BTCUSDT",
            "contractType": "PERPETUAL",
            "status": "TRADING",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                {"filterType": "LOT_SIZE", "stepSize": "0.001", "minQty": "0.001", "maxQty": "1000"},
                {"filterType": "MIN_NOTIONAL", "notional": "5"}
            ]
        }]
    }"#;
    let provider: Arc<dyn StartupPrecisionProvider> = Arc::new(StaticFixturePrecisionProvider {
        bybit_linear_json: Some(bybit_json.to_string()),
        binance_usdm_json: Some(binance_usdm_json.to_string()),
        binance_spot_json: None,
        direct: HashMap::new(),
    });

    let cfg = paper_formula_config(
        VenueType::Bybit,
        Some("linear"),
        "1000PEPEUSDT",
        VenueId::BYBIT_LINEAR,
        Decimal::new(1, 7),
        Decimal::from(100),
    );
    let mut rt = SystemBuilder::new(cfg)
        .with_startup_precision_provider(Arc::clone(&provider))
        .with_bundle_precision_expectations(vec![BundlePrecisionExpectation {
            venue: VenueId::BINANCE_FUTURES,
            symbol: Symbol::new("BTCUSDT"),
            tick_size: Decimal::new(1, 1),
            lot_size: Decimal::new(1, 3),
            min_order_qty: Some(Decimal::new(1, 3)),
            min_notional: Some(Decimal::from(5)),
        }])
        .build();

    rt.start()
        .await
        .expect("Bybit Linear + Binance USD-M exchange-info fixtures validate cleanly");
    {
        let engine = rt.engine.lock().await;
        let pepe = engine
            .canonical_book_precision(&VenueSymbol::new(
                VenueId::BYBIT_LINEAR,
                Symbol::new("1000PEPEUSDT"),
            ))
            .expect("1000PEPEUSDT precision registered");
        assert_eq!(pepe.tick_size.exact(), Decimal::new(1, 7));
        let btc = engine
            .canonical_book_precision(&VenueSymbol::new(
                VenueId::BINANCE_FUTURES,
                Symbol::new("BTCUSDT"),
            ))
            .expect("BTCUSDT USD-M precision registered");
        assert_eq!(btc.tick_size.exact(), Decimal::new(1, 1));
    }
    rt.stop().await.expect("stops cleanly");
}

#[tokio::test]
async fn p2_1_p2_4_p2_6_strategy_map_instance_routing_conflict_rejection_and_json_parser() {
    // [P2-1] StrategyMap with instance-ID key ("factor:BTCUSDT" => "BITGET") and default_venue
    // resolves VenueId::BITGET (NOT venues[0] = BINANCE), matching venue_registry.rs!
    let mut cfg = SystemConfig::default();
    cfg.engine.reconcile_interval_ms = 0;
    cfg.quotes_only = true;
    cfg.venues.push(VenueConfig {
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
        execution_mode: Some("Paper".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: None,
        simulate_execution: true,
        symbol_catalog: Vec::new(),
        data_config: None,
        execution_config: None,
    });
    cfg.router = Some(ports::RouterConfig::StrategyMap {
        strategy_venues: HashMap::from([("factor:BTCUSDT".to_string(), "BITGET".to_string())]),
        default_venue: "BITGET".to_string(),
    });
    cfg.strategies.push(RuntimeStrategyConfig {
        name: "factor".to_string(),
        strategy_type: StrategyType::Formula,
        symbols: vec![Symbol::new("BTCUSDT"), Symbol::new("ETHUSDT")],
        params: StrategyParams::Formula {
            ast: runtime::FactorAst::Terminal(runtime::FactorTerminal::Constant("0.0".to_string())),
            max_order_notional: Decimal::from(50),
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            execution_contract: None,
        },
        risk_limits: StrategyRiskLimits::default(),
    });
    let reqs = runtime::derive_strategy_execution_requirements(&cfg).expect("derive reqs");
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].strategy_name, "factor:BTCUSDT");
    assert_eq!(reqs[0].venue, VenueId::BITGET);
    assert_eq!(reqs[1].strategy_name, "factor:ETHUSDT");
    assert_eq!(reqs[1].venue, VenueId::BITGET);

    // The router consults the exact instance ID, even when a group mapping exists.
    cfg.router = Some(ports::RouterConfig::StrategyMap {
        strategy_venues: HashMap::from([
            ("factor".into(), "BITGET".into()),
            ("factor:ETHUSDT".into(), "BITGET".into()),
        ]),
        default_venue: "BINANCE".into(),
    });
    let reqs = runtime::derive_strategy_execution_requirements(&cfg).unwrap();
    assert_eq!(reqs[0].strategy_name, "factor:BTCUSDT");
    assert_eq!(reqs[0].venue, VenueId::BINANCE);
    assert_eq!(reqs[1].venue, VenueId::BITGET);

    // SameVenue & RoundRobin router resolution.
    cfg.router = Some(ports::RouterConfig::SameVenue {
        default_venue: "BYBIT_LINEAR".to_string(),
    });
    let same_reqs = runtime::derive_strategy_execution_requirements(&cfg).expect("SameVenue");
    assert!(same_reqs.iter().all(|r| r.venue == VenueId::BYBIT_LINEAR));

    cfg.router = Some(ports::RouterConfig::RoundRobin {
        venues: vec!["BITGET".to_string(), "BYBIT_LINEAR".to_string()],
    });
    let rr_reqs = runtime::derive_strategy_execution_requirements(&cfg).expect("RoundRobin");
    assert_eq!(rr_reqs.len(), 4);

    // [P2-4] Conflicting bundle precisions across two strategies for the same (venue, symbol)
    // must fail closed at startup!
    let mut conflict_cfg = paper_formula_config(
        VenueType::Bybit,
        Some("linear"),
        "BTCUSDT",
        VenueId::BYBIT_LINEAR,
        Decimal::new(1, 1),
        Decimal::new(1, 3),
    );
    let mut second_strategy = conflict_cfg.strategies[0].clone();
    second_strategy.name = "formula-startup-conflict".to_string();
    if let StrategyParams::Formula {
        execution_contract: Some(ref mut contract),
        ..
    } = second_strategy.params
    {
        contract.venue_spec.tick_size = hft_core::Price(Decimal::new(5, 1));
    }
    conflict_cfg.strategies.push(second_strategy);
    let mut conflict_rt = SystemBuilder::new(conflict_cfg).build();
    let err = conflict_rt
        .start()
        .await
        .expect_err("conflicting multi-strategy bundle precision must fail closed");
    assert!(
        err.to_string().contains("startup precision mismatch"),
        "unexpected error: {err}"
    );

    // [P2-6] Binance Spot parser uses strict serde_json (rejects YAML-only non-JSON syntax).
    let yaml_only = "symbols:\n  - symbol: BTCUSDT\n    status: TRADING\n";
    assert!(
        parse_binance_spot_exchange_info_precisions(yaml_only, &[Symbol::new("BTCUSDT")]).is_err()
    );
}

#[tokio::test]
async fn p2_r2_cross_venue_same_symbol_precision_conflict_fails_closed_and_identical_succeeds() {
    let prec_001 = InstrumentPrecision::new(
        hft_core::TickSize::from_decimal(Decimal::new(1, 1)).expect("tick"),
        hft_core::LotSize::from_decimal(Decimal::new(1, 3)).expect("lot"),
        LotQty::from_lots(1),
        None,
        Decimal::from(5),
        None,
    )
    .expect("0.001 lot precision");
    let prec_01 = InstrumentPrecision::new(
        hft_core::TickSize::from_decimal(Decimal::new(1, 1)).expect("tick"),
        hft_core::LotSize::from_decimal(Decimal::new(1, 2)).expect("lot"),
        LotQty::from_lots(1),
        None,
        Decimal::from(5),
        None,
    )
    .expect("0.01 lot precision");

    let make_two_venue_cfg = || {
        let mut cfg = SystemConfig {
            quotes_only: true,
            ..Default::default()
        };
        cfg.engine.reconcile_interval_ms = 0;
        cfg.venues.push(VenueConfig {
            name: "bybit-linear".to_string(),
            account_id: None,
            venue_type: VenueType::Bybit,
            ws_public: None,
            ws_private: None,
            rest: None,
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
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: None,
        });
        cfg.venues.push(VenueConfig {
            name: "binance-spot".to_string(),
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
            execution_mode: Some("Paper".to_string()),
            capabilities: VenueCapabilities::default(),
            inst_type: None,
            simulate_execution: true,
            symbol_catalog: Vec::new(),
            data_config: None,
            execution_config: None,
        });
        cfg
    };

    // 1. Identical precision for BTCUSDT across BYBIT_LINEAR and BINANCE succeeds cleanly.
    let mut direct_same = HashMap::new();
    direct_same.insert(
        (VenueId::BYBIT_LINEAR, "BTCUSDT".to_string()),
        prec_001.clone(),
    );
    direct_same.insert((VenueId::BINANCE, "BTCUSDT".to_string()), prec_001.clone());
    let same_provider: Arc<dyn StartupPrecisionProvider> =
        Arc::new(StaticFixturePrecisionProvider {
            bybit_linear_json: None,
            binance_usdm_json: None,
            binance_spot_json: None,
            direct: direct_same,
        });
    let mut rt_ok = SystemBuilder::new(make_two_venue_cfg())
        .with_startup_precision_provider(same_provider)
        .with_bundle_precision_expectations(vec![
            BundlePrecisionExpectation {
                venue: VenueId::BYBIT_LINEAR,
                symbol: Symbol::new("BTCUSDT"),
                tick_size: Decimal::new(1, 1),
                lot_size: Decimal::new(1, 3),
                min_order_qty: Some(Decimal::new(1, 3)),
                min_notional: Some(Decimal::from(5)),
            },
            BundlePrecisionExpectation {
                venue: VenueId::BINANCE,
                symbol: Symbol::new("BTCUSDT"),
                tick_size: Decimal::new(1, 1),
                lot_size: Decimal::new(1, 3),
                min_order_qty: Some(Decimal::new(1, 3)),
                min_notional: Some(Decimal::from(5)),
            },
        ])
        .build();
    rt_ok
        .start()
        .await
        .expect("identical cross-venue precision for same symbol must succeed");
    {
        let engine = rt_ok.engine.lock().await;
        assert_eq!(
            engine
                .canonical_book_precision(&VenueSymbol::new(
                    VenueId::BYBIT_LINEAR,
                    Symbol::new("BTCUSDT")
                ))
                .expect("bybit prec")
                .lot_size
                .exact(),
            Decimal::new(1, 3)
        );
        assert_eq!(
            engine
                .canonical_book_precision(&VenueSymbol::new(
                    VenueId::BINANCE,
                    Symbol::new("BTCUSDT")
                ))
                .expect("binance prec")
                .lot_size
                .exact(),
            Decimal::new(1, 3)
        );
        assert_eq!(
            engine
                .ledger_instrument(&Symbol::new("BTCUSDT"))
                .and_then(|i| i.precision.as_ref())
                .expect("ledger prec")
                .lot_size
                .exact(),
            Decimal::new(1, 3)
        );
    }
    rt_ok.stop().await.expect("stop");

    // 2. Conflicting lot_size (0.001 vs 0.01) for BTCUSDT across BYBIT_LINEAR and BINANCE fails closed
    //    AND leaves ZERO partial registrations on Engine!
    let mut direct_conflict = HashMap::new();
    direct_conflict.insert(
        (VenueId::BYBIT_LINEAR, "BTCUSDT".to_string()),
        prec_001.clone(),
    );
    direct_conflict.insert((VenueId::BINANCE, "BTCUSDT".to_string()), prec_01.clone());
    let conflict_provider: Arc<dyn StartupPrecisionProvider> =
        Arc::new(StaticFixturePrecisionProvider {
            bybit_linear_json: None,
            binance_usdm_json: None,
            binance_spot_json: None,
            direct: direct_conflict,
        });
    let mut rt_bad = SystemBuilder::new(make_two_venue_cfg())
        .with_startup_precision_provider(conflict_provider)
        .with_bundle_precision_expectations(vec![
            BundlePrecisionExpectation {
                venue: VenueId::BYBIT_LINEAR,
                symbol: Symbol::new("BTCUSDT"),
                tick_size: Decimal::new(1, 1),
                lot_size: Decimal::new(1, 3),
                min_order_qty: Some(Decimal::new(1, 3)),
                min_notional: Some(Decimal::from(5)),
            },
            BundlePrecisionExpectation {
                venue: VenueId::BINANCE,
                symbol: Symbol::new("BTCUSDT"),
                tick_size: Decimal::new(1, 1),
                lot_size: Decimal::new(1, 2),
                min_order_qty: Some(Decimal::new(1, 2)),
                min_notional: Some(Decimal::from(5)),
            },
        ])
        .build();
    let err = rt_bad
        .start()
        .await
        .expect_err("conflicting cross-venue lot_size for same symbol must fail closed");
    assert!(
        err.to_string()
            .contains("conflicting cross-venue AccountLedger precision"),
        "unexpected error: {err}"
    );
    {
        let engine = rt_bad.engine.lock().await;
        assert!(engine.ledger_instrument(&Symbol::new("BTCUSDT")).is_none());
        assert!(engine
            .canonical_book_precision(&VenueSymbol::new(
                VenueId::BYBIT_LINEAR,
                Symbol::new("BTCUSDT")
            ))
            .is_none());
    }

    // 3. Direct Engine::register_startup_instrument_precision rejects conflicting symbol registration.
    let mut direct_engine = engine::Engine::new(engine::EngineConfig::default());
    let inst_bybit = engine::LedgerInstrument {
        symbol: Symbol::new("BTCUSDT"),
        venue_symbol: "BTCUSDT".to_string(),
        venue: VenueId::BYBIT_LINEAR,
        asset_class: AssetClass::Crypto,
        product_type: ProductType::Perp,
        precision: None,
    };
    let inst_binance = engine::LedgerInstrument {
        symbol: Symbol::new("BTCUSDT"),
        venue_symbol: "BTCUSDT".to_string(),
        venue: VenueId::BINANCE,
        asset_class: AssetClass::Crypto,
        product_type: ProductType::Spot,
        precision: None,
    };
    direct_engine
        .register_startup_instrument_precision(inst_bybit, prec_001.clone())
        .expect("first registration succeeds");
    direct_engine
        .register_startup_instrument_precision(inst_binance.clone(), prec_001)
        .expect("identical cross-venue registration is idempotent");
    let conflict_err = direct_engine
        .register_startup_instrument_precision(inst_binance, prec_01)
        .expect_err("conflicting precision for existing symbol must fail closed");
    assert!(conflict_err
        .to_string()
        .contains("conflicting AccountLedger InstrumentPrecision"));
}

#[cfg(feature = "adapter-bybit-data")]
#[tokio::test]
async fn p2_r2_bybit_linear_pagination_follows_next_page_cursor_and_rejects_cursor_loop() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn spawn_mock_bybit_server<F>(
        max_requests: usize,
        handler: F,
    ) -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>)
    where
        F: Fn(&str, usize) -> String + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let req_line = req.lines().next().unwrap_or("");
                let hit = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                let body = handler(req_line, hit);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    // 1. Two-page pagination: BTCUSDT on page 1, ETHUSDT on page 2 with special chars in cursor.
    let (base_url, hits, srv) = spawn_mock_bybit_server(2, |req_line, hit| {
        if hit == 1 {
            assert!(
                req_line.contains("/v5/market/instruments-info?category=linear&limit=1000"),
                "unexpected page 1 request: {req_line}"
            );
            assert!(!req_line.contains("cursor="));
            r#"{
                "retCode": 0,
                "retMsg": "OK",
                "result": {
                    "category": "linear",
                    "nextPageCursor": "page2+token/1==",
                    "list": [{
                        "symbol": "BTCUSDT",
                        "contractType": "LinearPerpetual",
                        "status": "Trading",
                        "priceFilter": {"tickSize": "0.10"},
                        "lotSizeFilter": {"qtyStep": "0.001", "minOrderQty": "0.001", "minNotionalValue": "5"}
                    }]
                }
            }"#
            .to_string()
        } else {
            assert!(
                req_line.contains("cursor=page2%2Btoken%2F1%3D%3D"),
                "expected RFC-3986 encoded cursor on page 2, got: {req_line}"
            );
            r#"{
                "retCode": 0,
                "retMsg": "OK",
                "result": {
                    "category": "linear",
                    "nextPageCursor": "",
                    "list": [{
                        "symbol": "ETHUSDT",
                        "contractType": "LinearPerpetual",
                        "status": "Trading",
                        "priceFilter": {"tickSize": "0.01"},
                        "lotSizeFilter": {"qtyStep": "0.01", "minOrderQty": "0.01", "minNotionalValue": "5"}
                    }]
                }
            }"#
            .to_string()
        }
    });

    let provider = runtime::LiveExchangeInfoPrecisionProvider;
    let symbols = vec![Symbol::new("ETHUSDT"), Symbol::new("BTCUSDT")];
    let resolved = provider
        .fetch_precisions(VenueId::BYBIT_LINEAR, Some(&base_url), &symbols)
        .await
        .expect("page-2 symbol ETHUSDT must resolve via nextPageCursor");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].0, Symbol::new("ETHUSDT"));
    assert_eq!(resolved[0].1.tick_size.exact(), Decimal::new(1, 2));
    assert_eq!(resolved[1].0, Symbol::new("BTCUSDT"));
    assert_eq!(resolved[1].1.tick_size.exact(), Decimal::new(1, 1));
    let _ = srv.join();

    // 2. Repeating nextPageCursor without progress fails closed immediately.
    let (loop_url, loop_hits, loop_srv) = spawn_mock_bybit_server(2, |_req_line, _hit| {
        r#"{
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "category": "linear",
                "nextPageCursor": "stuck-cursor-token",
                "list": [{
                    "symbol": "BTCUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "priceFilter": {"tickSize": "0.10"},
                    "lotSizeFilter": {"qtyStep": "0.001", "minOrderQty": "0.001", "minNotionalValue": "5"}
                }]
            }
        }"#
        .to_string()
    });
    let loop_err = provider
        .fetch_precisions(
            VenueId::BYBIT_LINEAR,
            Some(&loop_url),
            &[Symbol::new("SOLUSDT")],
        )
        .await
        .expect_err("repeating nextPageCursor must fail closed");
    assert!(
        loop_err.to_string().contains("repeated cursor"),
        "unexpected error: {loop_err}"
    );
    assert_eq!(loop_hits.load(Ordering::SeqCst), 2);
    let _ = loop_srv.join();
}
