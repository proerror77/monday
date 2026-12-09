use hft_core::{
    AssetClass, FixedPrice, FixedQuantity, LocalReceiveTimestamp, MarketDataTimestamps, OrderId,
    Price, ProductType, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use hft_model_runtime::prediction_probability::{
    BinaryEpisodeV1, ProbabilityReversalSpecV1, PROBABILITY_REVERSAL_SCHEMA,
};
use ports::{
    AccountView, BookLevel, ExecutionEvent, L2BookView, LedgerOrderSummary, LedgerReadView,
    MarketEvent, MarketSnapshot, ProviderBookIdentity, Strategy, StrategyContext,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use strategy_probability_reversal::{ProbabilityReversalStrategy, ProbabilityStrategyConfig};

struct TestOrder {
    client_order_id: Option<String>,
    order_id: Option<OrderId>,
    strategy_id: String,
    symbol: Symbol,
    side: Side,
    is_open: bool,
}

#[derive(Default)]
struct TestLedger {
    account: AccountView,
    orders: HashMap<String, TestOrder>,
    order_id_to_key: HashMap<OrderId, String>,
}

impl TestLedger {
    fn submit(&mut self, key: &str, client_order_id: Option<&str>, symbol: &Symbol, side: Side) {
        self.orders.insert(
            key.to_string(),
            TestOrder {
                client_order_id: client_order_id.map(str::to_string),
                order_id: None,
                strategy_id: "probability".to_string(),
                symbol: symbol.clone(),
                side,
                is_open: true,
            },
        );
    }

    fn bind(&mut self, key: &str, order_id: OrderId) {
        if let Some(order) = self.orders.get_mut(key) {
            order.order_id = Some(order_id.clone());
            self.order_id_to_key.insert(order_id, key.to_string());
        }
    }

    fn close_by_key(&mut self, key: &str) {
        if let Some(order) = self.orders.get_mut(key) {
            order.is_open = false;
        }
    }

    fn close_by_id(&mut self, order_id: &OrderId) {
        if let Some(key) = self.order_id_to_key.get(order_id) {
            if let Some(order) = self.orders.get_mut(key) {
                order.is_open = false;
            }
        }
    }

    fn context(&self) -> StrategyContext<'_> {
        StrategyContext {
            account: &self.account,
            book: None,
            ledger: Some(self),
        }
    }
}

impl LedgerReadView for TestLedger {
    fn account(&self) -> &AccountView {
        &self.account
    }

    fn order_id_for_client(&self, client_order_id: &str) -> Option<&OrderId> {
        self.orders
            .values()
            .find(|order| order.client_order_id.as_deref() == Some(client_order_id))
            .and_then(|order| order.order_id.as_ref())
    }

    fn order_info_by_id(&self, order_id: &OrderId) -> Option<LedgerOrderSummary<'_>> {
        let key = self.order_id_to_key.get(order_id)?;
        let order = self.orders.get(key)?;
        Some(LedgerOrderSummary {
            client_order_id: order.client_order_id.as_deref(),
            order_id: order.order_id.as_ref(),
            strategy_id: order.strategy_id.as_str(),
            symbol: &order.symbol,
            side: order.side,
            tif: TimeInForce::IOC,
            reduce_only: false,
            is_open: order.is_open,
        })
    }

    fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
        self.orders
            .values()
            .any(|order| order.is_open && &order.symbol == symbol)
    }

    fn has_open_order_for_strategy_symbol(&self, strategy_id: &str, symbol: &Symbol) -> bool {
        self.orders.values().any(|order| {
            order.is_open && order.strategy_id == strategy_id && &order.symbol == symbol
        })
    }
}

fn config() -> ProbabilityStrategyConfig {
    ProbabilityStrategyConfig {
        name: "probability".into(),
        spec: ProbabilityReversalSpecV1 {
            schema: PROBABILITY_REVERSAL_SCHEMA.into(),
            episodes: vec![BinaryEpisodeV1 {
                episode_id: "episode-1".into(),
                condition_id: "condition-1".into(),
                underlying: "BTCUSDT".into(),
                venue: "POLYMARKET".into(),
                up_token: "123".into(),
                down_token: "456".into(),
                start_us: 1_000_000,
                end_us: 301_000_000,
            }],
            prev_prob_low: 0.3,
            curr_prob_high: 0.6,
            prev_prob_high: 0.7,
            curr_prob_low: 0.4,
            take_profit_prob: 0.85,
            stop_loss_prob: 0.5,
            min_time_remaining_secs: 1,
            max_time_remaining_secs: 5,
            stake_usd: Decimal::from(10),
            max_positions: 1000,
            max_daily_trades: 1000,
            quote_max_age_us: 500_000,
        },
        max_order_notional: Decimal::from(10),
        max_order_quantity: Decimal::from(100),
    }
}
fn quote(token: &str, ask: i64, time: u64, sequence: u64) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(token),
        timestamp: time,
        bids: vec![BookLevel {
            price: Price(Decimal::new(ask - 2, 2)),
            quantity: Quantity(Decimal::from(100)),
        }],
        asks: vec![BookLevel {
            price: Price(Decimal::new(ask, 2)),
            quantity: Quantity(Decimal::from(100)),
        }],
        sequence,
        source_venue: Some(VenueId::POLYMARKET),
        timestamps: MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(time)),
        provider_identity: Some(ProviderBookIdentity {
            market: "condition-1".into(),
            book_hash: None,
        }),
    })
}

#[test]
fn original_up_and_down_thresholds_produce_typed_share_orders() {
    let mut ledger = TestLedger::default();
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    assert_eq!(
        strategy.supported_asset_classes(),
        &[AssetClass::PredictionMarket]
    );
    assert!(strategy
        .on_market_event_with_context(&quote("123", 25, 297_000_000, 1), &ledger.context())
        .is_empty());
    let intents =
        strategy.on_market_event_with_context(&quote("123", 65, 298_000_000, 2), &ledger.context());
    assert_eq!(intents.len(), 1);
    let intent = &intents[0];
    assert_eq!(intent.symbol, Symbol::new("123"));
    assert_eq!(intent.side, Side::Buy);
    assert_eq!(intent.asset_class, AssetClass::PredictionMarket);
    assert_eq!(intent.product_type, ProductType::PredictionMarket);
    assert_eq!(intent.target_venue, Some(VenueId::POLYMARKET));
    assert!(intent.quantity.0 * intent.price.unwrap().0 <= Decimal::from(10));
    assert_eq!(strategy.intent_semantic_deadline(intent), Some(301_000_000));
    // Active open order in canonical ledger blocks duplicate entries on the same token.
    ledger.submit("cid-1", Some("cid-1"), &intent.symbol, intent.side);
    strategy.on_market_event_with_context(&quote("123", 25, 298_100_000, 3), &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 65, 298_200_000, 4), &ledger.context())
        .is_empty());

    let ledger = TestLedger::default();
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    strategy.on_market_event_with_context(&quote("123", 75, 297_000_000, 1), &ledger.context());
    strategy.on_market_event_with_context(&quote("456", 20, 298_900_000, 1), &ledger.context());
    let intents =
        strategy.on_market_event_with_context(&quote("123", 35, 299_000_000, 2), &ledger.context());
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].symbol, Symbol::new("456"));
    assert_eq!(intents[0].price, Some(Price(Decimal::new(20, 2))));
}

#[test]
fn down_quote_never_invents_an_unobserved_up_probability() {
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    let ledger = TestLedger::default();
    strategy.on_market_event_with_context(&quote("456", 20, 297_000_000, 1), &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 35, 297_100_000, 1), &ledger.context())
        .is_empty());
    strategy.on_market_event_with_context(&quote("123", 75, 297_200_000, 2), &ledger.context());
    strategy.on_market_event_with_context(&quote("456", 20, 297_250_000, 2), &ledger.context());
    let actual =
        strategy.on_market_event_with_context(&quote("123", 35, 297_300_000, 3), &ledger.context());
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].symbol, Symbol::new("456"));
}

#[test]
fn unsubmitted_foreign_reports_cannot_change_pending_or_daily_count_and_unrelated_positions_do_not_consume_strategy_cap(
) {
    let mut cfg = config();
    cfg.spec.max_daily_trades = 1;
    cfg.spec.max_positions = 1;
    let mut strategy = ProbabilityReversalStrategy::new(cfg).unwrap();
    let mut ledger = TestLedger::default();
    let symbol = Symbol::new("BTCUSDT");
    ledger.account.positions.insert(
        symbol.clone(),
        ports::Position {
            symbol,
            quantity: Quantity(Decimal::from(10)),
            avg_price: Price(Decimal::from(100)),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    );
    strategy.on_market_event_with_context(&quote("123", 25, 297_000_000, 1), &ledger.context());
    let proposal = strategy
        .on_market_event_with_context(&quote("123", 65, 297_100_000, 2), &ledger.context())
        .remove(0);
    // An externally observed foreign order (no client_order_id) in ledger cannot consume daily_entries.
    let foreign = OrderId("unsubmitted-foreign".into());
    ledger.submit("foreign-key", None, &proposal.symbol, proposal.side);
    ledger.bind("foreign-key", foreign.clone());
    strategy.observe_execution_state_with_ledger(
        &ExecutionEvent::Fill {
            order_id: foreign.clone(),
            price: proposal.price.unwrap(),
            quantity: Quantity(Decimal::ONE),
            timestamp: 297_300_000,
            fill_id: "foreign-fill".into(),
        },
        &ledger,
    );
    // While an open order exists on the symbol, no duplicate entry is emitted.
    strategy.on_market_event_with_context(&quote("123", 25, 297_500_000, 3), &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 65, 297_600_000, 4), &ledger.context())
        .is_empty());
    // Once the foreign order closes, daily_entries is still 0 so a fresh entry is permitted.
    ledger.close_by_id(&foreign);
    strategy.on_market_event_with_context(&quote("123", 25, 297_700_000, 5), &ledger.context());
    assert_eq!(
        strategy
            .on_market_event_with_context(&quote("123", 65, 297_800_000, 6), &ledger.context())
            .len(),
        1,
        "foreign fill did not consume the one-entry daily budget"
    );
}

#[test]
fn ledger_open_order_gates_retry_until_unsent_rejection_releases_canonical_order() {
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    let mut ledger = TestLedger::default();
    strategy.on_market_event_with_context(&quote("123", 25, 297_000_000, 1), &ledger.context());
    let first = strategy
        .on_market_event_with_context(&quote("123", 65, 297_100_000, 2), &ledger.context())
        .remove(0);
    // Not submitted to ledger -> immediately retriable.
    strategy.on_market_event_with_context(&quote("123", 25, 297_200_000, 3), &ledger.context());
    let queued = strategy
        .on_market_event_with_context(&quote("123", 65, 297_300_000, 4), &ledger.context())
        .remove(0);
    assert_eq!(queued.symbol, first.symbol);
    // Committed PendingNew in canonical ledger -> blocks duplicate entry.
    ledger.submit(
        "actual-client",
        Some("actual-client"),
        &queued.symbol,
        queued.side,
    );
    strategy.on_market_event_with_context(&quote("123", 25, 297_500_000, 5), &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 65, 298_000_000, 6), &ledger.context())
        .is_empty());
    // Unsent rejection transitions canonical ledger order to terminal -> retry immediately allowed.
    ledger.close_by_key("actual-client");
    strategy.on_market_event_with_context(&quote("123", 25, 298_200_000, 7), &ledger.context());
    assert_eq!(
        strategy
            .on_market_event_with_context(&quote("123", 65, 298_300_000, 8), &ledger.context())
            .len(),
        1
    );
}

#[test]
fn wrong_episode_clock_invalid_price_and_stale_down_cannot_enter() {
    let ledger = TestLedger::default();
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    strategy.on_market_event_with_context(&quote("123", 75, 297_000_000, 1), &ledger.context());
    strategy.on_market_event_with_context(&quote("456", 20, 297_100_000, 1), &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 35, 299_000_000, 2), &ledger.context())
        .is_empty());
    for (ask, time, sequence) in [
        (0, 299_100_000, 3),
        (100, 299_200_000, 4),
        (65, 301_000_000, 5),
        (65, 296_000_000, 1),
    ] {
        assert!(strategy
            .on_market_event_with_context(&quote("123", ask, time, sequence), &ledger.context())
            .is_empty());
    }
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    let mut wrong = quote("123", 25, 297_000_000, 1);
    if let MarketEvent::Snapshot(snapshot) = &mut wrong {
        snapshot.provider_identity.as_mut().unwrap().market = "foreign".into();
    }
    strategy.on_market_event_with_context(&wrong, &ledger.context());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 65, 298_000_000, 2), &ledger.context())
        .is_empty());
    assert!(strategy
        .on_market_event_with_context(&quote("999", 65, 298_100_000, 1), &ledger.context())
        .is_empty());
    let mut strategy = ProbabilityReversalStrategy::new(config()).unwrap();
    let mut empty = quote("123", 25, 297_000_000, 1);
    if let MarketEvent::Snapshot(snapshot) = &mut empty {
        snapshot.asks[0].quantity = Quantity::zero();
    }
    assert!(strategy
        .on_market_event_with_context(&empty, &ledger.context())
        .is_empty());
    assert!(strategy
        .on_market_event_with_context(&quote("123", 65, 298_000_000, 2), &ledger.context())
        .is_empty());
}

#[test]
fn config_rejects_cross_episode_tokens_and_nonfinite_thresholds() {
    let mut bad = config();
    let mut episode = bad.spec.episodes[0].clone();
    episode.episode_id = "episode-2".into();
    episode.condition_id = "condition-2".into();
    bad.spec.episodes.push(episode);
    assert!(ProbabilityReversalStrategy::new(bad).is_err());
    let mut bad = config();
    bad.spec.curr_prob_high = f64::NAN;
    assert!(ProbabilityReversalStrategy::new(bad).is_err());
    let mut bad = config();
    bad.spec.episodes[0].up_token = "00123".into();
    assert!(ProbabilityReversalStrategy::new(bad).is_err());
}

#[test]
fn authoritative_partial_position_remains_until_full_close_and_exit_is_bounded() {
    let mut cfg = config();
    cfg.max_order_quantity = Decimal::from(3);
    let mut strategy = ProbabilityReversalStrategy::new(cfg).unwrap();
    let symbol = Symbol::new("123");
    let mut ledger = TestLedger::default();
    ledger.account.positions.insert(
        symbol.clone(),
        ports::Position {
            symbol: symbol.clone(),
            quantity: Quantity(Decimal::from(10)),
            avg_price: Price(Decimal::new(65, 2)),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    );
    let exits =
        strategy.on_market_event_with_context(&quote("123", 90, 297_000_000, 1), &ledger.context());
    assert_eq!(exits[0].side, Side::Sell);
    assert_eq!(exits[0].quantity, Quantity(Decimal::from(3)));
    let order_id = OrderId("exit-1".into());
    ledger.submit("exit-client", Some("exit-client"), &symbol, Side::Sell);
    ledger.bind("exit-client", order_id.clone());
    // While exit order is open, a follow-up L2BookView update does not stack a second exit.
    let bid_prices = [FixedPrice::from_f64(0.88)];
    let ask_prices = [FixedPrice::from_f64(0.90)];
    let bid_quantities = [FixedQuantity::from_f64(100.0)];
    let ask_quantities = [FixedQuantity::from_f64(100.0)];
    let update = MarketEvent::Update(ports::BookUpdate {
        symbol: symbol.clone(),
        timestamp: 297_050_000,
        bids: Vec::new(),
        asks: Vec::new(),
        first_sequence: Some(2),
        sequence: 2,
        is_snapshot: false,
        source_venue: Some(VenueId::POLYMARKET),
        timestamps: MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(297_050_000)),
    });
    let l2_ctx = StrategyContext {
        account: &ledger.account,
        book: Some(L2BookView {
            symbol: &symbol,
            venue: VenueId::POLYMARKET,
            timestamp: 297_050_000,
            sequence: 2,
            bid_prices: &bid_prices,
            bid_quantities: &bid_quantities,
            ask_prices: &ask_prices,
            ask_quantities: &ask_quantities,
        }),
        ledger: Some(&ledger),
    };
    assert!(strategy
        .on_market_event_with_context(&update, &l2_ctx)
        .is_empty());

    // Partial fill reduces position to 7 and completes exit-1; episode is NOT retired yet.
    ledger.account.positions.get_mut(&symbol).unwrap().quantity = Quantity(Decimal::from(7));
    ledger.close_by_id(&order_id);
    strategy.observe_execution_state_with_ledger(
        &ExecutionEvent::Fill {
            order_id: order_id.clone(),
            price: Price(Decimal::new(88, 2)),
            quantity: Quantity(Decimal::from(3)),
            timestamp: 297_100_000,
            fill_id: "partial-1".into(),
        },
        &ledger,
    );
    strategy.observe_execution_state_with_ledger(
        &ExecutionEvent::OrderCompleted {
            order_id,
            final_price: Price(Decimal::new(88, 2)),
            total_filled: Quantity(Decimal::from(3)),
            timestamp: 297_100_000,
        },
        &ledger,
    );
    let remaining =
        strategy.on_market_event_with_context(&quote("123", 90, 297_200_000, 3), &ledger.context());
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].quantity, Quantity(Decimal::from(3)));
    assert!(strategy
        .on_market_event_with_context(&quote("123", 90, 301_000_000, 4), &ledger.context())
        .is_empty());
}
