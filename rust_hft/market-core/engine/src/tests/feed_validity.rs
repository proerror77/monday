use super::*;
use crate::execution_worker::{CancelScope, ControlCommand};
use crate::feed_validity::{FeedValidity, FeedValidityConfig, FeedValidityGate, StaleReason};
use hft_core::{
    AccountId, ExchangeEventTimestamp, LocalReceiveTimestamp, MarketDataTimestamps, OrderId, Price,
    Quantity, Side, Symbol, Timestamp, VenueId, VenueSymbol,
};
use ports::{
    BookLevel, BookUpdate, ExecutionEvent, MarketEvent, MarketSnapshot, OrderIntent,
    OrderIntentEnvelope, RiskManager, RiskReviewContext, Strategy, TopOfBook, VenueSpec,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn snapshot_with_ts(
    venue: VenueId,
    symbol: &str,
    sequence: u64,
    bid: f64,
    ask: f64,
    exchange_us: u64,
    recv_us: u64,
) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(symbol),
        timestamp: exchange_us,
        bids: vec![BookLevel::new_unchecked(bid, 5.0)],
        asks: vec![BookLevel::new_unchecked(ask, 5.0)],
        sequence,
        source_venue: Some(venue),
        timestamps: MarketDataTimestamps {
            exchange_event: Some(ExchangeEventTimestamp::new(exchange_us)),
            exchange_trade: None,
            local_receive: Some(LocalReceiveTimestamp::new(recv_us)),
        },
        provider_identity: None,
    })
}

fn update_with_ts(
    venue: VenueId,
    symbol: &str,
    seq: u64,
    bid: f64,
    ask: f64,
    exchange_us: u64,
    recv_us: u64,
) -> MarketEvent {
    MarketEvent::Update(BookUpdate {
        symbol: Symbol::new(symbol),
        timestamp: exchange_us,
        bids: vec![BookLevel::new_unchecked(bid, 5.0)],
        asks: vec![BookLevel::new_unchecked(ask, 5.0)],
        sequence: seq,
        first_sequence: Some(seq),
        is_snapshot: false,
        source_venue: Some(venue),
        timestamps: MarketDataTimestamps {
            exchange_event: Some(ExchangeEventTimestamp::new(exchange_us)),
            exchange_trade: None,
            local_receive: Some(LocalReceiveTimestamp::new(recv_us)),
        },
    })
}

fn quote_with_ts(
    venue: VenueId,
    symbol: &str,
    seq: u64,
    bid: f64,
    ask: f64,
    exchange_us: u64,
    recv_us: u64,
) -> MarketEvent {
    MarketEvent::Quote(TopOfBook {
        symbol: Symbol::new(symbol),
        timestamp: exchange_us,
        bid: BookLevel::new_unchecked(bid, 5.0),
        ask: BookLevel::new_unchecked(ask, 5.0),
        sequence: seq,
        source_venue: Some(venue),
        timestamps: MarketDataTimestamps {
            exchange_event: Some(ExchangeEventTimestamp::new(exchange_us)),
            exchange_trade: None,
            local_receive: Some(LocalReceiveTimestamp::new(recv_us)),
        },
    })
}

struct CountingQuoteStrategy {
    id: String,
    dispatches: Arc<AtomicUsize>,
    disconnects: Arc<AtomicUsize>,
    venue: VenueId,
}

impl Strategy for CountingQuoteStrategy {
    fn on_market_event(
        &mut self,
        event: &MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<OrderIntent> {
        if matches!(event, MarketEvent::Disconnect { .. }) {
            self.disconnects.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        self.dispatches.fetch_add(1, Ordering::Relaxed);
        let mut intent = test_intent();
        intent.target_venue = Some(self.venue);
        intent.strategy_id = self.id.clone();
        vec![intent]
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        &self.id
    }
}

struct TimestampRecordingRisk {
    updates: Arc<Mutex<Vec<(Symbol, Timestamp)>>>,
}

impl RiskManager for TimestampRecordingRisk {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        _context: RiskReviewContext<'_>,
        _venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        envelopes
    }

    fn on_execution_event(&mut self, _event: &ExecutionEvent) {}

    fn update_market_data_timestamp(&mut self, symbol: &Symbol, timestamp_us: Timestamp) {
        self.updates
            .lock()
            .unwrap()
            .push((symbol.clone(), timestamp_us));
    }

    fn emergency_stop(&mut self) -> Result<(), HftError> {
        Ok(())
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        HashMap::new()
    }

    fn should_halt_trading(&self, _account: &ports::AccountView) -> bool {
        false
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        ports::RiskMetrics {
            max_drawdown: Decimal::ZERO,
            current_drawdown: Decimal::ZERO,
            var_1d: Decimal::ZERO,
            leverage: Decimal::ZERO,
            concentration_risk: Decimal::ZERO,
            order_rate: Decimal::ZERO,
            last_update: 0,
        }
    }
}

#[test]
fn feed_validity_gate_state_transitions_and_freshness_hysteresis() {
    let mut gate = FeedValidityGate::new(FeedValidityConfig {
        stale_age_us: 30_000_000,
        fresh_age_us: 2_000_000,
        silence_limit_us: 30_000_000,
        gap_hold_us: 10_000_000,
        ..Default::default()
    });
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    gate.register_symbol(key.clone());
    assert_eq!(gate.state(&key), FeedValidity::NotSeeded);
    assert!(!gate.is_valid(&key));
    assert!(!gate.is_faulted(&key));

    let base_us = 1_765_000_000_000_000_u64;
    let seed = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        1,
        100.0,
        101.0,
        base_us,
        base_us + 50_000,
    );
    let out = gate.on_market_event(&seed, base_us + 50_000, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
    assert!(!out.should_cancel_open_orders);
    assert!(out.recovered_valid);
    assert!(gate.requote_due(&key));
    assert!(gate.take_requote_due(&key));
    assert!(!gate.requote_due(&key));

    // Arrival lag > 30s trips Stale(ArrivalLag) and triggers cancel-all.
    let stale_recv = base_us + 40_000_000;
    let stale_ev = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        2,
        100.0,
        101.0,
        base_us + 5_000_000,
        stale_recv,
    );
    let out = gate.on_market_event(&stale_ev, stale_recv, false);
    assert_eq!(
        gate.state(&key),
        FeedValidity::Stale {
            since_us: stale_recv,
            reason: StaleReason::ArrivalLag,
        }
    );
    assert!(out.entered_stale);
    assert!(out.should_cancel_open_orders);
    assert!(gate.invalid_since_seen_valid(&key));

    // Hysteresis: 5s arrival lag (< 30s stale_age_us but >= 2s fresh_age_us) stays Stale.
    let backlog_recv = stale_recv + 5_000_000;
    let backlog_ev = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        3,
        100.0,
        101.0,
        backlog_recv - 5_000_000,
        backlog_recv,
    );
    let out = gate.on_market_event(&backlog_ev, backlog_recv, false);
    assert!(matches!(gate.state(&key), FeedValidity::Stale { .. }));
    assert!(!out.recovered_valid);

    // Fresh arrival lag (< 2s) clears Stale -> Valid with requote_due.
    let fresh_recv = backlog_recv + 1_000_000;
    let fresh_ev = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        4,
        100.0,
        101.0,
        fresh_recv - 100_000,
        fresh_recv,
    );
    let out = gate.on_market_event(&fresh_ev, fresh_recv, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
    assert!(out.recovered_valid);
    assert!(!gate.invalid_since_seen_valid(&key));
    assert!(gate.requote_due(&key));
}

#[test]
fn feed_validity_gate_crossed_and_gapped_recovery_semantics() {
    let mut gate = FeedValidityGate::new(FeedValidityConfig {
        gap_hold_us: 10_000_000,
        ..Default::default()
    });
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("ETHUSDT"));
    let t0 = 1_765_000_000_000_000_u64;

    // Seed with locked book (bid == ask) allowed by default.
    let locked = snapshot_with_ts(VenueId::BYBIT_LINEAR, "ETHUSDT", 1, 2000.0, 2000.0, t0, t0);
    gate.on_market_event(&locked, t0, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);

    // Crossed Update trips Crossed.
    let crossed_upd = update_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        2,
        2002.0,
        2000.0,
        t0 + 1_000,
        t0 + 1_000,
    );
    let out = gate.on_market_event(&crossed_upd, t0 + 1_000, true);
    assert!(matches!(gate.state(&key), FeedValidity::Crossed { .. }));
    assert!(out.entered_crossed);
    assert!(out.should_cancel_open_orders);

    // Uncrossed Snapshot recovers to Valid.
    let uncrossed = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        3,
        1999.0,
        2001.0,
        t0 + 2_000,
        t0 + 2_000,
    );
    let out = gate.on_market_event(&uncrossed, t0 + 2_000, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
    assert!(out.recovered_valid);

    // Crossed Quote also trips Crossed.
    let out = gate.on_crossed_quote(key.clone(), t0 + 3_000);
    assert!(matches!(gate.state(&key), FeedValidity::Crossed { .. }));
    assert!(out.entered_crossed);
    assert!(out.should_cancel_open_orders);

    // Uncrossed Quote recovers to Valid.
    let good_quote = quote_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        4,
        1999.0,
        2001.0,
        t0 + 4_000,
        t0 + 4_000,
    );
    let out = gate.on_market_event(&good_quote, t0 + 4_000, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
    assert!(out.recovered_valid);

    // Disconnect enters Gapped for gap_hold_us = 10s.
    let disc = gate.on_disconnect(
        Some(VenueId::BYBIT_LINEAR),
        Some(&Symbol::new("ETHUSDT")),
        t0 + 5_000,
    );
    assert!(disc.entered_gapped);
    assert!(disc.should_cancel_open_orders);
    assert_eq!(
        gate.state(&key),
        FeedValidity::Gapped {
            until_us: t0 + 10_005_000,
        }
    );

    // Snapshot BEFORE gap_hold_us expires holds Gapped even though reseed was observed.
    let early_snap = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        10,
        1999.0,
        2001.0,
        t0 + 5_000_000,
        t0 + 5_000_000,
    );
    gate.on_market_event(&early_snap, t0 + 5_000_000, false);
    assert!(matches!(gate.state(&key), FeedValidity::Gapped { .. }));

    // Fresh gap without a prior snapshot: re-entering Gapped is idempotent (no duplicate cancel-all)
    // and resets reseed tracking so a delta AFTER gap_hold_us MUST stay Gapped.
    let t_gap2 = t0 + 12_000_000;
    let disc2 = gate.on_disconnect(
        Some(VenueId::BYBIT_LINEAR),
        Some(&Symbol::new("ETHUSDT")),
        t_gap2,
    );
    assert!(!disc2.should_cancel_open_orders);
    let after_delta = update_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        11,
        1999.0,
        2001.0,
        t_gap2 + 11_000_000,
        t_gap2 + 11_000_000,
    );
    gate.on_market_event(&after_delta, t_gap2 + 11_000_000, false);
    assert!(matches!(gate.state(&key), FeedValidity::Gapped { .. }));

    // Fresh uncrossed Snapshot AFTER gap_hold_us releases Gapped -> Valid with requote_due.
    let reseed_snap = snapshot_with_ts(
        VenueId::BYBIT_LINEAR,
        "ETHUSDT",
        12,
        1999.0,
        2001.0,
        t_gap2 + 11_001_000,
        t_gap2 + 11_001_000,
    );
    let out = gate.on_market_event(&reseed_snap, t_gap2 + 11_001_000, false);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
    assert!(out.recovered_valid);
    assert!(gate.requote_due(&key));
}

fn admit_local_intent(
    engine: &mut Engine,
    client_order_id: &str,
    venue: VenueId,
    symbol: &str,
    price: i64,
    strategy_id: &str,
    ts: Timestamp,
) {
    let mut intent = test_intent();
    intent.symbol = Symbol::new(symbol);
    intent.target_venue = Some(venue);
    intent.price = Some(Price(Decimal::from(price)));
    intent.strategy_id = strategy_id.to_string();
    let envelope = OrderIntentEnvelope::new(intent, OrderIntentLifecycle::default())
        .with_client_order_id(client_order_id.to_string())
        .with_account_id(AccountId("acct-test".to_string()));
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: ts,
        })
        .expect("submit local order into canonical ledger");
}

#[test]
fn engine_not_seeded_suppresses_quoting_without_cancel_all() {
    let mut engine = Engine::new(EngineConfig::default());
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    engine.register_feed_symbol(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    let dispatches = Arc::new(AtomicUsize::new(0));
    let disconnects = Arc::new(AtomicUsize::new(0));
    engine.register_strategy(CountingQuoteStrategy {
        id: "quote-strat".to_string(),
        dispatches: Arc::clone(&dispatches),
        disconnects: Arc::clone(&disconnects),
        venue: VenueId::BYBIT_LINEAR,
    });
    let ingester = engine.create_event_ingester_pair();

    // Trade before initial snapshot keeps symbol NotSeeded and suppresses quoting without cancel-all.
    let now = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Trade(Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: now,
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::ONE),
            side: Side::Buy,
            trade_id: "t-unseeded-1".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            aggregate: None,
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(now)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(now)),
            },
        }))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::NotSeeded);
    assert_eq!(dispatches.load(Ordering::Relaxed), 0);
    assert_eq!(
        engine
            .telemetry()
            .counters
            .feed_cancel_all_triggers
            .load(Ordering::Relaxed),
        0
    );

    // Valid uncrossed snapshot seeds -> Valid and immediately dispatches strategy.
    let now2 = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            2,
            99.0,
            101.0,
            now2,
            now2,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
    assert_eq!(dispatches.load(Ordering::Relaxed), 1);
}

#[test]
fn engine_fault_triggers_sync_cancel_all_racing_ack_cancel_and_clean_recovery() {
    let mut config = EngineConfig::default();
    config.feed_validity.gap_hold_us = 0;
    let mut engine = Engine::new(config);
    engine.account_ledger = AccountLedger::with_cash_balance(Decimal::from(100_000));
    engine
        .account_ledger
        .confirm_exchange_readback(&HashSet::new(), &HashSet::new(), now_micros())
        .unwrap();
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.execution_control_sender = Some(ctrl_tx);
    let dispatches = Arc::new(AtomicUsize::new(0));
    let disconnects = Arc::new(AtomicUsize::new(0));
    engine.register_strategy(CountingQuoteStrategy {
        id: "quote-strat".to_string(),
        dispatches: Arc::clone(&dispatches),
        disconnects: Arc::clone(&disconnects),
        venue: VenueId::BYBIT_LINEAR,
    });
    let ingester = engine.create_event_ingester_pair();
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));

    // 1. Seed valid book.
    let now = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            1,
            99.0,
            101.0,
            now,
            now,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
    assert_eq!(dispatches.load(Ordering::Relaxed), 1);

    // 2. Register a locally admitted open resting order in canonical AccountLedger.
    let resting_id = OrderId("ord-resting-1".to_string());
    admit_local_intent(
        &mut engine,
        "cid-resting-1",
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        99,
        "quote-strat",
        now,
    );
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: resting_id.clone(),
            client_order_id: Some("cid-resting-1".to_string()),
            account_id: Some(AccountId("acct-test".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(99))),
            arrival_price: Some(Price(Decimal::from(99))),
            timestamp: now,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "quote-strat".to_string(),
        })
        .unwrap();
    assert!(ctrl_rx.try_recv().is_err());

    // 3. Crossed Snapshot trips Crossed, synchronously cancels resting_id, and suppresses strategy.
    let now2 = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            2,
            102.0,
            100.0,
            now2,
            now2,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert!(matches!(
        engine.feed_validity().state(&key),
        FeedValidity::Crossed { .. }
    ));
    assert_eq!(
        dispatches.load(Ordering::Relaxed),
        1,
        "strategy dispatch must be suppressed while Crossed"
    );
    match ctrl_rx.try_recv().expect("sync cancel-all emitted") {
        ControlCommand::CancelOrders { targets, scope, .. } => {
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, resting_id);
            assert!(matches!(
                scope,
                CancelScope::Filter {
                    symbol: Some(ref s),
                    venue: Some(VenueId::BYBIT_LINEAR)
                } if s == &Symbol::new("BTCUSDT")
            ));
        }
        other => panic!("expected CancelOrders, got {other:?}"),
    }
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&resting_id)
            .unwrap()
            .state,
        LedgerOrderState::CancelPending
    );
    let snap = engine.telemetry().counters.snapshot();
    assert_eq!(snap.feed_crossed_transitions, 1);
    assert_eq!(snap.feed_cancel_all_triggers, 1);

    // 4. Racing-ack defense: OrderNew arriving while Crossed is immediately canceled.
    let racing_id = OrderId("ord-racing-2".to_string());
    admit_local_intent(
        &mut engine,
        "cid-racing-2",
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        99,
        "quote-strat",
        now2,
    );
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: racing_id.clone(),
            client_order_id: Some("cid-racing-2".to_string()),
            account_id: Some(AccountId("acct-test".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(99))),
            arrival_price: Some(Price(Decimal::from(99))),
            timestamp: now2,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "quote-strat".to_string(),
        })
        .unwrap();
    match ctrl_rx.try_recv().expect("racing-ack cancel emitted") {
        ControlCommand::CancelOrders { targets, scope, .. } => {
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, racing_id);
            assert!(matches!(scope, CancelScope::Explicit));
        }
        other => panic!("expected explicit CancelOrders for racing ack, got {other:?}"),
    }
    assert_eq!(
        engine
            .account_ledger()
            .order_by_id(&racing_id)
            .unwrap()
            .state,
        LedgerOrderState::CancelPending
    );
    assert_eq!(
        engine
            .telemetry()
            .counters
            .feed_cancel_all_triggers
            .load(Ordering::Relaxed),
        2
    );

    // 5. Disconnect notification still reaches strategy while faulted (does not suppress Disconnect).
    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Disconnect {
            reason: "seq gap".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Some(Symbol::new("BTCUSDT")),
            connection_started_at: None,
        })
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(disconnects.load(Ordering::Relaxed), 1);
    assert_eq!(
        engine
            .telemetry()
            .counters
            .feed_gapped_transitions
            .load(Ordering::Relaxed),
        1
    );

    // 6. Recovery on valid uncrossed Snapshot resumes strategy dispatch immediately.
    let now3 = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            10,
            99.0,
            101.0,
            now3,
            now3,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);
    assert_eq!(dispatches.load(Ordering::Relaxed), 2);
}

#[test]
fn engine_silence_cancels_orders_evicts_stale_book_and_wires_risk_timestamps() {
    let mut config = EngineConfig::default();
    config.feed_validity.silence_limit_us = 5_000_000;
    config.ingestion.stale_threshold_us = 5_000_000;
    let mut engine = Engine::new(config);
    engine.account_ledger = AccountLedger::with_cash_balance(Decimal::from(100_000));
    engine
        .account_ledger
        .confirm_exchange_readback(&HashSet::new(), &HashSet::new(), now_micros())
        .unwrap();
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.execution_control_sender = Some(ctrl_tx);

    let risk_updates = Arc::new(Mutex::new(Vec::new()));
    engine.register_risk_manager(TimestampRecordingRisk {
        updates: Arc::clone(&risk_updates),
    });
    let ingester = engine.create_event_ingester_pair();
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));

    let now = now_micros();
    ingester
        .lock()
        .unwrap()
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            1,
            99.0,
            101.0,
            now,
            now,
        ))
        .unwrap();
    engine.tick().unwrap();

    // RiskManager received live market-data timestamp on valid event.
    let recorded = risk_updates.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, Symbol::new("BTCUSDT"));
    assert!(recorded[0].1 >= now);
    drop(recorded);

    // Place locally admitted resting order and advance past silence_limit_us.
    let order_id = OrderId("ord-silent-1".to_string());
    admit_local_intent(
        &mut engine,
        "cid-silent-1",
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        99,
        "test",
        now,
    );
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("cid-silent-1".to_string()),
            account_id: Some(AccountId("acct-test".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(99))),
            arrival_price: Some(Price(Decimal::from(99))),
            timestamp: now,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "test".to_string(),
        })
        .unwrap();

    let newly_stale = engine.evaluate_feed_silence(now + 10_000_000);
    assert_eq!(newly_stale, 1);
    assert!(matches!(
        engine.feed_validity().state(&key),
        FeedValidity::Stale {
            reason: StaleReason::Silence,
            ..
        }
    ));
    match ctrl_rx.try_recv().expect("silence cancel-all emitted") {
        ControlCommand::CancelOrders { targets, .. } => {
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, order_id);
        }
        other => panic!("expected CancelOrders on silence, got {other:?}"),
    }
    assert!(
        !engine.aggregation_engine.orderbooks.contains_key(&key),
        "cleanup_stale_data must evict silent stale orderbook"
    );
    let snap = engine.telemetry().counters.snapshot();
    assert_eq!(snap.feed_stale_transitions, 1);
    assert_eq!(snap.feed_cancel_all_triggers, 1);
}
