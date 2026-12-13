use super::*;

#[test]
fn test_catalog_lookup() {
    let config = InstrumentCatalogConfig {
        venues: vec![VenueMeta {
            venue_id: VenueId::BINANCE,
            name: "Binance".into(),
            rest_endpoint: Some("https://api.binance.com".into()),
            ws_public_endpoint: None,
            ws_private_endpoint: None,
            capabilities: VenueCapabilities {
                supports_incremental_book: true,
                ..Default::default()
            },
            metadata: HashMap::new(),
        }],
        instruments: vec![InstrumentMeta {
            symbol: Symbol::new("BTCUSDT"),
            venue: VenueId::BINANCE,
            base: "BTC".into(),
            quote: "USDT".into(),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            regulatory_profile: RegulatoryProfile::None,
            underlying_symbol: None,
            issuer: None,
            tick_size: Decimal::new(1, 1),
            lot_size: Decimal::new(1, 3),
            min_order_qty: Some(Decimal::new(1, 3)),
            min_notional_value: Some(Decimal::from(5)),
            contract_multiplier: None,
            leverage: Some(50.0),
            metadata: HashMap::new(),
        }],
    };

    let catalog = InstrumentCatalog::new(config);
    let meta = catalog
        .instrument(&InstrumentId::new(format!(
            "BTCUSDT@{}",
            VenueId::BINANCE.as_str()
        )))
        .expect("instrument should exist");
    assert_eq!(meta.base, "BTC");
    assert_eq!(meta.tick_size, Decimal::new(1, 1));
    assert!(catalog.has_symbol(&Symbol::new("BTCUSDT")));

    let precision = meta.precision().expect("valid BTCUSDT precision");
    assert_eq!(precision.tick_size.exact(), Decimal::new(1, 1));
    assert_eq!(precision.lot_size.exact(), Decimal::new(1, 3));
    assert_eq!(precision.min_order_lots, LotQty::from_lots(1));
    assert_eq!(precision.min_notional_quote, Decimal::from(5));
    assert_eq!(precision.price_bounds, None);

    let instrument_id = InstrumentId::new(format!("BTCUSDT@{}", VenueId::BINANCE.as_str()));
    let (symbol, venue) = instrument_id.split().expect("split instrument id");
    assert_eq!(symbol.as_str(), "BTCUSDT");
    assert_eq!(venue, VenueId::BINANCE);
    assert_eq!(instrument_id.symbol().unwrap().as_str(), "BTCUSDT");
    assert_eq!(instrument_id.venue_id().unwrap(), VenueId::BINANCE);

    assert!(catalog.has_instrument(&Symbol::new("BTCUSDT"), &VenueId::BINANCE));
    let ids = catalog.instrument_ids_for_venue(&VenueId::BINANCE);
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].0, instrument_id.0);
}

#[test]
fn test_instrument_meta_serde_backward_compatibility_and_precision() {
    let legacy_json = r#"{
        "symbol": "1000PEPEUSDT",
        "venue": "BYBIT_LINEAR",
        "base": "1000PEPE",
        "quote": "USDT",
        "product_type": "Perp",
        "tick_size": 0.0000001,
        "lot_size": 100.0
    }"#;
    let meta: InstrumentMeta =
        serde_json::from_str(legacy_json).expect("legacy InstrumentMeta deserializes");
    assert_eq!(meta.min_order_qty, None);
    assert_eq!(meta.min_notional_value, None);

    let precision = meta.precision().expect("1000PEPEUSDT precision");
    assert_eq!(precision.tick_size.scale(), 7);
    assert_eq!(precision.tick_size.exact(), Decimal::new(1, 7));
    assert_eq!(precision.lot_size.exact(), Decimal::from(100));
    assert_eq!(precision.min_order_lots, LotQty::from_lots(1));
    assert_eq!(precision.min_notional_quote, Decimal::ZERO);
    assert_eq!(precision.price_bounds, None);

    let poly_json = r#"{
        "symbol": "token-yes",
        "venue": "POLYMARKET",
        "base": "YES",
        "quote": "USDC",
        "asset_class": "PredictionMarket",
        "product_type": "PredictionMarket",
        "tick_size": 0.01,
        "lot_size": 0.000001
    }"#;
    let poly_meta: InstrumentMeta =
        serde_json::from_str(poly_json).expect("Polymarket InstrumentMeta deserializes");
    let poly_precision = poly_meta.precision().expect("Polymarket precision");
    assert_eq!(poly_precision.min_order_lots, LotQty::ZERO);
    assert_eq!(
        poly_precision.price_bounds,
        Some((TickPrice::ZERO, TickPrice::from_ticks(100)))
    );

    let explicit_json = r#"{
        "symbol": "BTCUSDT",
        "venue": "BINANCE_FUTURES",
        "base": "BTC",
        "quote": "USDT",
        "product_type": "Perp",
        "tick_size": 0.1,
        "lot_size": 0.001,
        "min_order_qty": "0.002",
        "min_notional_value": "5.5"
    }"#;
    let explicit_meta: InstrumentMeta =
        serde_json::from_str(explicit_json).expect("explicit InstrumentMeta deserializes");
    let explicit_precision = explicit_meta.precision().expect("explicit precision");
    assert_eq!(explicit_precision.min_order_lots, LotQty::from_lots(2));
    assert_eq!(explicit_precision.min_notional_quote, Decimal::new(55, 1));
}

#[test]
fn test_instrument_meta_precision_rejects_invalid_steps_and_minimums() {
    let mut meta = InstrumentMeta {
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
    };
    assert!(matches!(
        meta.precision(),
        Err(PrecisionError::NonPositiveStep(_))
    ));

    meta.tick_size = Decimal::from(-1);
    assert!(matches!(
        meta.precision(),
        Err(PrecisionError::NonPositiveStep(_))
    ));

    meta.tick_size = Decimal::new(1, 1);
    meta.min_order_qty = Some(Decimal::new(-1, 3));
    assert!(matches!(
        meta.precision(),
        Err(PrecisionError::InvalidMinOrderQty(_))
    ));

    meta.min_order_qty = None;
    meta.min_notional_value = Some(Decimal::from(-1));
    assert!(matches!(
        meta.precision(),
        Err(PrecisionError::NegativeMinNotional(_))
    ));
}

#[test]
fn test_instrument_meta_exact_decimal_string_and_fail_closed_serde() {
    let sub_micro_json = r#"{
        "symbol": "SHIBUSDT",
        "venue": "BYBIT_LINEAR",
        "base": "SHIB",
        "quote": "USDT",
        "product_type": "Perp",
        "tick_size": "0.00000001",
        "lot_size": "1000"
    }"#;
    let meta: InstrumentMeta =
        serde_json::from_str(sub_micro_json).expect("string tick_size deserializes");
    assert_eq!(meta.tick_size, Decimal::new(1, 8));
    assert_eq!(meta.lot_size, Decimal::from(1000));
    let prec = meta.precision().expect("valid 8-dp precision");
    assert_eq!(prec.tick_size.scale(), 8);
    assert_eq!(prec.tick_size.exact(), Decimal::new(1, 8));
    assert_eq!(
        prec.quantize_price(Decimal::new(123, 8), RoundingMode::Exact)
            .unwrap(),
        TickPrice::from_ticks(123)
    );

    for bad_tick in [
        r#"0"#,
        r#"0.0"#,
        r#"-0.01"#,
        r#""0""#,
        r#""-1""#,
        r#""NaN""#,
        r#""Infinity""#,
        r#""""#,
        r#"" 0.1""#,
    ] {
        let payload = format!(
            r#"{{"symbol":"BAD","venue":"BINANCE","base":"B","quote":"U","tick_size":{bad_tick},"lot_size":"0.01"}}"#
        );
        assert!(
            serde_json::from_str::<InstrumentMeta>(&payload).is_err(),
            "must reject invalid tick_size {bad_tick}"
        );
    }
}
