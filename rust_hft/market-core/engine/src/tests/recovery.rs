#![allow(unused_imports)]
use super::*;
use crate::aggregation::MarketView;
use crate::engine_dedup::AccountingEventDeduper;
use crate::*;
use hft_core::{
    now_micros, HftError, LatencyCaptureBoundary, LatencyStage, MarketDataTimestamps, OrderType,
    Price, Quantity, Side, Symbol, VenueId, VenueSymbol,
};
use ports::{
    AggregateTradeMetadata, AggregatedBar, ExecutionEvent, MarketEvent, OrderIntent,
    OrderIntentEnvelope, OrderIntentLifecycle, Trade, TradeStreamMode,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[test]
fn portfolio_mtm_collision_fails_before_update_and_disconnect_keeps_spot() {
    let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_portfolio_manager(Box::new(RecordingPortfolio::new(updates.clone())));
    let ingester = engine.create_event_ingester_pair();

    ingester
        .lock()
        .unwrap()
        .ingest(venue_snapshot(VenueId::BINANCE, 1, 99.0, 101.0))
        .unwrap();
    engine.tick().expect("Spot snapshot publishes");
    assert_eq!(updates.lock().unwrap().len(), 1);

    ingester
        .lock()
        .unwrap()
        .ingest(venue_snapshot(VenueId::BINANCE_FUTURES, 1, 199.0, 201.0))
        .unwrap();
    let error = engine
        .tick()
        .expect_err("same-symbol Spot/USD-M collision must fail closed");
    assert!(error.to_string().contains("mark-to-market collision"));
    assert_eq!(engine.trading_mode(), TradingMode::Paused);
    assert_eq!(updates.lock().unwrap().len(), 1);

    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Disconnect {
            reason: "USD-M stream reset".to_string(),
            source_venue: Some(VenueId::BINANCE_FUTURES),
            symbol: Some(Symbol::new("BTCUSDT")),
            connection_started_at: None,
        })
        .unwrap();
    engine
        .tick()
        .expect("Spot book remains usable after USD-M disconnect");
    let market = engine.get_market_view();
    assert!(market
        .orderbooks
        .contains_key(&VenueSymbol::new(VenueId::BINANCE, Symbol::new("BTCUSDT"))));
    assert!(!market.orderbooks.contains_key(&VenueSymbol::new(
        VenueId::BINANCE_FUTURES,
        Symbol::new("BTCUSDT")
    )));
    assert_eq!(updates.lock().unwrap().len(), 2);
}

#[test]
fn accounting_event_deduper_has_a_bounded_replay_horizon() {
    let mut deduper = AccountingEventDeduper::with_capacity(2);
    let key = |id: &str| (hft_core::OrderId("logical-1".to_string()), id.to_string());

    assert!(deduper.insert(key("fill:1")));
    assert!(deduper.insert(key("fill:2")));
    assert!(!deduper.insert(key("fill:1")));
    assert!(deduper.insert(key("fill:3")));
    assert_eq!(deduper.ids.len(), 2);
    assert_eq!(deduper.fifo.len(), 2);
    assert!(deduper.insert(key("fill:1")), "oldest ID was evicted");
    assert_eq!(deduper.ids.len(), 2);
}

#[test]
fn accounting_event_deduper_restores_the_ordered_recent_horizon() {
    let order_id = hft_core::OrderId("logical-1".to_string());
    let state = ports::PortfolioState {
        account_view: ports::AccountView::default(),
        total_fees: Decimal::ZERO,
        order_meta: HashMap::new(),
        market_prices: HashMap::new(),
        processed_fill_ids: HashMap::from([(
            order_id.clone(),
            HashSet::from([
                "old".to_string(),
                "recent-1".to_string(),
                "recent-2".to_string(),
            ]),
        )]),
        processed_fee_ids: HashMap::new(),
        recent_accounting_event_ids: vec![
            (order_id.clone(), "fill:recent-1".to_string()),
            (order_id.clone(), "fill:recent-2".to_string()),
        ],
        reconciliation_exceptions: Vec::new(),
        canonical_state_digest: None,
    };

    let mut restored =
        AccountingEventDeduper::from_portfolio_state(&state, 2).expect("ordered replay state");

    assert!(!restored.insert((order_id.clone(), "fill:recent-1".to_string())));
    assert!(!restored.insert((order_id.clone(), "fill:recent-2".to_string())));
    assert!(restored.insert((order_id, "fill:old".to_string())));
}

#[test]
fn accounting_event_deduper_rejects_oversized_unordered_legacy_state() {
    let state = ports::PortfolioState {
        account_view: ports::AccountView::default(),
        total_fees: Decimal::ZERO,
        order_meta: HashMap::new(),
        market_prices: HashMap::new(),
        processed_fill_ids: HashMap::from([(
            hft_core::OrderId("logical-1".to_string()),
            HashSet::from(["one".to_string(), "two".to_string(), "three".to_string()]),
        )]),
        processed_fee_ids: HashMap::new(),
        recent_accounting_event_ids: Vec::new(),
        reconciliation_exceptions: Vec::new(),
        canonical_state_digest: None,
    };

    let error = match AccountingEventDeduper::from_portfolio_state(&state, 2) {
        Ok(_) => panic!("unordered state beyond the bounded horizon must fail closed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("unordered accounting IDs"));
}
