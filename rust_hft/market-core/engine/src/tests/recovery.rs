#![allow(unused_imports)]
use super::*;
use crate::*;
use hft_core::{Price, Quantity, Side, Symbol, VenueId, VenueSymbol};
use ports::{ExecutionEvent, MarketEvent};
use rust_decimal::Decimal;

#[test]
fn portfolio_mtm_collision_fails_before_update_and_disconnect_keeps_spot() {
    let mut engine = Engine::new(EngineConfig::default());
    engine.set_account_ledger(AccountLedger::new());
    let ingester = engine.create_event_ingester_pair();

    ingester
        .lock()
        .unwrap()
        .ingest(venue_snapshot(VenueId::BINANCE, 1, 99.0, 101.0))
        .unwrap();
    engine.tick().expect("Spot snapshot publishes");
    let seq_after_spot = engine.account_ledger().sequence();
    assert_eq!(
        engine
            .account_ledger()
            .market_prices()
            .get(&Symbol::new("BTCUSDT")),
        Some(&Price(Decimal::from(100)))
    );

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
    assert_eq!(engine.account_ledger().sequence(), seq_after_spot);
    assert_eq!(
        engine
            .account_ledger()
            .market_prices()
            .get(&Symbol::new("BTCUSDT")),
        Some(&Price(Decimal::from(100)))
    );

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
    assert!(engine.account_ledger().sequence() > seq_after_spot);
}

#[test]
fn ledger_checkpoint_preserves_accounting_idempotency_across_restore() {
    let mut src = Engine::new(EngineConfig::default());
    src.set_account_ledger(AccountLedger::with_cash_balance(Decimal::from(1_000)));
    let order_id = hft_core::OrderId("logical-1".to_string());
    src.handle_execution_event(&ExecutionEvent::OrderNew {
        order_id: order_id.clone(),
        client_order_id: Some("cid-1".to_string()),
        account_id: Some(hft_core::AccountId("acct-1".to_string())),
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(Decimal::ONE),
        requested_price: Some(Price(Decimal::from(100))),
        arrival_price: None,
        timestamp: 1,
        venue: Some(VenueId::BYBIT_LINEAR),
        strategy_id: "strat-1".to_string(),
    })
    .unwrap();
    let fill = ExecutionEvent::Fill {
        order_id: order_id.clone(),
        price: Price(Decimal::from(100)),
        quantity: Quantity(Decimal::ONE),
        timestamp: 2,
        fill_id: "fill-1".to_string(),
    };
    let fee = ExecutionEvent::FeeCharged {
        order_id: order_id.clone(),
        amount: Decimal::ONE,
        timestamp: 2,
        fill_id: "fill-1".to_string(),
    };
    src.handle_execution_event(&fill).unwrap();
    src.handle_execution_event(&fee).unwrap();
    let ckpt = src.export_ledger_checkpoint();

    let mut restored = Engine::new(EngineConfig::default());
    restored.import_ledger_checkpoint(ckpt).unwrap();
    let cash_before = restored.ledger_view().account().cash_balance;
    restored.handle_execution_event(&fill).unwrap();
    restored.handle_execution_event(&fee).unwrap();
    assert_eq!(restored.ledger_view().account().cash_balance, cash_before);
    assert!(restored
        .account_ledger()
        .has_accounting_event(&order_id, "fill-1", false));
    assert!(restored
        .account_ledger()
        .has_accounting_event(&order_id, "fill-1", true));
}
