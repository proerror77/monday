use super::*;
use crate::dataflow::EventIngester;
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
            exchange_publish: None,
        },
        provider_identity: None,
        is_synthetic: false,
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
            exchange_publish: None,
        },
        is_synthetic: false,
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
            exchange_publish: None,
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
                exchange_publish: None,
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

#[test]
fn probe_1a_bybit_cross_seq_overlay_eviction_and_canonical_crossed_detection() {
    let mut engine = Engine::new(EngineConfig::default());
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);
    let (mut ingester, consumer) = EventIngester::new(IngestionConfig::default());
    engine.register_event_consumer(consumer);

    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    let now = now_micros();

    // Seed L2 snapshot at cross-sequence 500_000 (100/101), then L1 Quote at seq=500_000 (100/101).
    ingester
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            500_000,
            100.0,
            101.0,
            now,
            now,
        ))
        .unwrap();
    ingester
        .ingest(quote_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            500_000,
            100.0,
            101.0,
            now + 100,
            now + 100,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);

    // Seed an open resting order on Bybit BTCUSDT.
    let order_id = OrderId("ord-probe-1a".to_string());
    admit_local_intent(
        &mut engine,
        "cid-probe-1a",
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        99,
        "test",
        now,
    );
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("cid-probe-1a".to_string()),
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

    // L2 rally to 105/106 (first_sequence=500_001, sequence=500_005) must evict the older
    // 100/101 L1 quote overlay and publish 105/106.
    ingester
        .ingest(MarketEvent::Update(BookUpdate {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: now + 200,
            bids: vec![
                BookLevel::new_unchecked(100.0, 0.0),
                BookLevel::new_unchecked(105.0, 5.0),
            ],
            asks: vec![
                BookLevel::new_unchecked(101.0, 0.0),
                BookLevel::new_unchecked(106.0, 5.0),
            ],
            first_sequence: Some(500_001),
            sequence: 500_005,
            is_snapshot: false,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(now + 200)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(now + 200)),
                exchange_publish: None,
            },
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();

    let published = engine
        .aggregation_engine
        .orderbooks
        .get(&key)
        .expect("published book");
    assert_eq!(
        published.bid_prices.first().copied(),
        Some(Price(Decimal::from(105)))
    );
    assert_eq!(
        published.ask_prices.first().copied(),
        Some(Price(Decimal::from(106)))
    );

    // Even if a newer uncrossed L1 Quote (seq=500_012, 105/106) overlays the book, a
    // self-crossing canonical L2 delta (seq=500_010, bid=108 > ask=106 in the same batch)
    // refuses stale-level eviction and must STILL trip FeedValidity::Crossed and synchronously
    // cancel open orders.
    ingester
        .ingest(quote_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            500_012,
            105.0,
            106.0,
            now + 250,
            now + 250,
        ))
        .unwrap();
    ingester
        .ingest(MarketEvent::Update(BookUpdate {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: now + 300,
            bids: vec![BookLevel::new_unchecked(108.0, 5.0)],
            asks: vec![BookLevel::new_unchecked(106.0, 5.0)],
            first_sequence: Some(500_006),
            sequence: 500_010,
            is_snapshot: false,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps {
                exchange_event: Some(ExchangeEventTimestamp::new(now + 300)),
                exchange_trade: None,
                local_receive: Some(LocalReceiveTimestamp::new(now + 300)),
                exchange_publish: None,
            },
            is_synthetic: false,
        }))
        .unwrap();
    engine.tick().unwrap();

    assert!(
        matches!(
            engine.feed_validity().state(&key),
            FeedValidity::Crossed { .. }
        ),
        "crossed canonical L2 book must trip FeedValidity::Crossed even under L1 quote overlay"
    );
    match ctrl_rx.try_recv().expect("crossed cancel-all emitted") {
        ControlCommand::CancelOrders { targets, .. } => {
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].order_id, order_id);
        }
        other => panic!("expected CancelOrders on crossed canonical L2, got {other:?}"),
    }
}

#[test]
fn probe_3a_cleanup_stale_data_preserves_canonical_books_across_quiet_lull() {
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = 30_000_000;
    cfg.feed_validity.silence_limit_us = 30_000_000;
    cfg.feed_validity.fresh_age_us = 2_000_000;
    let mut engine = Engine::new(cfg);
    let (mut ingester, consumer) = EventIngester::new(IngestionConfig {
        stale_threshold_us: u64::MAX,
        ..Default::default()
    });
    engine.register_event_consumer(consumer);

    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("SANDUSDT"));
    let t0 = now_micros();

    // Seed L2 snapshot at u=10.
    ingester
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "SANDUSDT",
            10,
            0.50,
            0.51,
            t0,
            t0,
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.feed_validity().state(&key), FeedValidity::Valid);

    // Simulate a 31s quiet lull + periodic cleanup_stale_data.
    let lull_now = t0 + 31_000_000;
    engine.evaluate_feed_silence(lull_now);
    engine.aggregation_engine.cleanup_stale_data(lull_now);
    assert!(
        matches!(
            engine.feed_validity().state(&key),
            FeedValidity::Stale {
                reason: StaleReason::Silence,
                ..
            }
        ),
        "31s quiet lull should mark the feed Stale(Silence)"
    );
    assert!(
        !engine.aggregation_engine.orderbooks.contains_key(&key),
        "stale published orderbook view should be evicted after 31s lull"
    );

    // Valid contiguous delta u=11 arrives fresh after the lull: canonical_books must still
    // be intact so u=11 applies cleanly and recovers Valid (NOT permanent Gapped!).
    let after_lull = lull_now + 100_000;
    ingester
        .ingest(update_with_ts(
            VenueId::BYBIT_LINEAR,
            "SANDUSDT",
            11,
            0.505,
            0.515,
            after_lull,
            after_lull,
        ))
        .unwrap();
    engine.tick().unwrap();

    assert_eq!(
        engine.feed_validity().state(&key),
        FeedValidity::Valid,
        "valid contiguous delta u=11 after quiet lull must recover Valid, not Gapped"
    );
    assert_eq!(
        engine
            .telemetry()
            .counters
            .snapshot()
            .feed_gapped_transitions,
        0
    );
    let republished = engine
        .aggregation_engine
        .orderbooks
        .get(&key)
        .expect("republished orderbook after u=11");
    assert_eq!(republished.sequence, 11);
}

#[test]
fn probe_1b_l2_gapped_does_not_recover_on_l1_quote_without_l2_snapshot() {
    let mut gate = FeedValidityGate::new(FeedValidityConfig {
        stale_age_us: 30_000_000,
        fresh_age_us: 2_000_000,
        silence_limit_us: 30_000_000,
        gap_hold_us: 10_000_000,
        ..FeedValidityConfig::default()
    });
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    let t0 = 5_000_000_000u64;

    // Seed as L2-depth-backed via Snapshot.
    gate.on_market_event(
        &snapshot_with_ts(VenueId::BYBIT_LINEAR, "BTCUSDT", 10, 100.0, 101.0, t0, t0),
        t0,
        false,
    );
    assert_eq!(gate.state(&key), FeedValidity::Valid);

    // L2 sequence gap enters Gapped for 10s.
    gate.on_market_event(
        &MarketEvent::Disconnect {
            reason: "Bybit L2 sequence gap".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Some(Symbol::new("BTCUSDT")),
            connection_started_at: None,
        },
        t0 + 1_000_000,
        false,
    );
    assert!(matches!(gate.state(&key), FeedValidity::Gapped { .. }));

    // Uninterrupted L1 Quote after gap_hold_us MUST NOT recover an L2-backed symbol!
    let t_after_hold = t0 + 12_000_000;
    gate.on_market_event(
        &quote_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            500_000,
            100.0,
            101.0,
            t_after_hold,
            t_after_hold,
        ),
        t_after_hold,
        false,
    );
    assert!(
        matches!(gate.state(&key), FeedValidity::Gapped { .. }),
        "L2-backed symbol must remain Gapped on L1 Quote without L2 Snapshot"
    );

    let mut newly_stale = Vec::new();
    gate.evaluate_silence(t_after_hold + 1_000_000, &mut newly_stale);
    assert!(
        matches!(gate.state(&key), FeedValidity::Gapped { .. }),
        "evaluate_silence must not promote L2-backed symbol without L2 Snapshot"
    );

    // Fresh uncrossed L2 Snapshot recovers cleanly to Valid.
    let t_snap = t_after_hold + 2_000_000;
    let outcome = gate.on_market_event(
        &snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            500_010,
            100.0,
            101.0,
            t_snap,
            t_snap,
        ),
        t_snap,
        false,
    );
    assert!(outcome.recovered_valid);
    assert_eq!(gate.state(&key), FeedValidity::Valid);
}

#[test]
fn probe_2a_recovery_hysteresis_stale_reseed_and_unseeded_update_guards() {
    let cfg = FeedValidityConfig {
        stale_age_us: 30_000_000,
        fresh_age_us: 2_000_000,
        silence_limit_us: 30_000_000,
        gap_hold_us: 10_000_000,
        ..FeedValidityConfig::default()
    };
    let t0 = 6_000_000_000u64;

    // (1) Stale(35s) -> Crossed(35s) -> Uncross(15s) must preserve hysteresis and NOT promote to Valid.
    let mut gate1 = FeedValidityGate::new(cfg);
    let key1 = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    gate1.on_market_event(
        &snapshot_with_ts(VenueId::BYBIT_LINEAR, "BTCUSDT", 1, 100.0, 101.0, t0, t0),
        t0,
        false,
    );
    gate1.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            2,
            100.0,
            101.0,
            t0 + 1_000_000,
            t0 + 36_000_000,
        ),
        t0 + 36_000_000,
        false,
    );
    assert!(matches!(gate1.state(&key1), FeedValidity::Stale { .. }));
    gate1.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            3,
            102.0,
            101.0,
            t0 + 2_000_000,
            t0 + 37_000_000,
        ),
        t0 + 37_000_000,
        true,
    );
    assert!(matches!(gate1.state(&key1), FeedValidity::Crossed { .. }));
    // Uncross with 15s lag (between 2s fresh_age and 30s stale_age) -> must enter Stale, NOT Valid!
    gate1.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            4,
            100.0,
            101.0,
            t0 + 23_000_000,
            t0 + 38_000_000,
        ),
        t0 + 38_000_000,
        false,
    );
    assert!(
        matches!(
            gate1.state(&key1),
            FeedValidity::Stale {
                reason: StaleReason::ArrivalLag,
                ..
            }
        ),
        "15s uncross after Stale(35s)->Crossed(35s) must stay Stale, got {:?}",
        gate1.state(&key1)
    );
    // Fresh <2s uncross now recovers to Valid.
    gate1.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            5,
            100.0,
            101.0,
            t0 + 38_500_000,
            t0 + 39_000_000,
        ),
        t0 + 39_000_000,
        false,
    );
    assert_eq!(gate1.state(&key1), FeedValidity::Valid);

    // (2) Gapped -> stale Snapshot (45s lag) -> evaluate_silence at gap_hold expiry must NOT promote!
    let mut gate2 = FeedValidityGate::new(cfg);
    let key2 = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("ETHUSDT"));
    gate2.on_market_event(
        &snapshot_with_ts(VenueId::BYBIT_LINEAR, "ETHUSDT", 1, 2000.0, 2001.0, t0, t0),
        t0,
        false,
    );
    gate2.on_disconnect(
        Some(VenueId::BYBIT_LINEAR),
        Some(&Symbol::new("ETHUSDT")),
        t0 + 1_000_000,
    );
    // 45s-stale snapshot arrives at t0 + 3s (while Gapped until t0 + 11s).
    gate2.on_market_event(
        &snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "ETHUSDT",
            2,
            2000.0,
            2001.0,
            t0 - 42_000_000,
            t0 + 3_000_000,
        ),
        t0 + 3_000_000,
        false,
    );
    let mut newly_stale = Vec::new();
    gate2.evaluate_silence(t0 + 11_000_000, &mut newly_stale);
    assert!(
        matches!(gate2.state(&key2), FeedValidity::Gapped { .. }),
        "45s-stale snapshot must not satisfy gap reseed or promote via evaluate_silence, got {:?}",
        gate2.state(&key2)
    );
    // Fresh snapshot (<2s lag) after gap hold recovers cleanly.
    gate2.on_market_event(
        &snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "ETHUSDT",
            3,
            2000.0,
            2001.0,
            t0 + 11_500_000,
            t0 + 12_000_000,
        ),
        t0 + 12_000_000,
        false,
    );
    assert_eq!(gate2.state(&key2), FeedValidity::Valid);

    // (3) NotSeeded -> Stale Update (35s) -> Fresh Update (0.1s) must NOT promote without Snapshot!
    let mut gate3 = FeedValidityGate::new(cfg);
    let key3 = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("SOLUSDT"));
    gate3.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "SOLUSDT",
            1,
            100.0,
            101.0,
            t0,
            t0 + 35_000_000,
        ),
        t0 + 35_000_000,
        false,
    );
    assert!(matches!(gate3.state(&key3), FeedValidity::Stale { .. }));
    gate3.on_market_event(
        &update_with_ts(
            VenueId::BYBIT_LINEAR,
            "SOLUSDT",
            2,
            100.0,
            101.0,
            t0 + 35_900_000,
            t0 + 36_000_000,
        ),
        t0 + 36_000_000,
        false,
    );
    assert!(
        !gate3.is_valid(&key3),
        "bare Update must never promote an unseeded slot to Valid, got {:?}",
        gate3.state(&key3)
    );
    // Only a real fresh Snapshot seeds and promotes to Valid.
    gate3.on_market_event(
        &snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "SOLUSDT",
            3,
            100.0,
            101.0,
            t0 + 36_900_000,
            t0 + 37_000_000,
        ),
        t0 + 37_000_000,
        false,
    );
    assert_eq!(gate3.state(&key3), FeedValidity::Valid);
}

#[test]
fn probe_5b_cold_start_venue_wide_disconnect_visible_in_summary_and_clears_on_recovery() {
    let mut gate = FeedValidityGate::new(FeedValidityConfig {
        gap_hold_us: 10_000_000,
        silence_limit_us: 30_000_000,
        ..FeedValidityConfig::default()
    });
    let t0 = 7_000_000_000u64;

    // Cold-start venue-wide disconnect BEFORE any symbol slot exists.
    let outcome = gate.on_disconnect(Some(VenueId::BYBIT_LINEAR), None, t0);
    assert!(outcome.entered_gapped);
    assert!(outcome.should_cancel_open_orders);

    // 61s later with still zero snapshots: summary MUST expose active_fault_count >= 1
    // and max_fault_duration_us >= 60s so Sentinel triggers SentinelAction::Stop.
    let summary_61s = gate.summary(t0 + 61_000_000);
    assert_eq!(summary_61s.active_fault_count, 1);
    assert_eq!(summary_61s.max_fault_duration_us, 61_000_000);

    // Now test clean expiry in evaluate_silence after reseed: fresh snapshot arrives during
    // gap hold, then evaluate_silence at gap_hold expiry promotes to Valid and clears venue_gaps.
    let mut gate2 = FeedValidityGate::new(FeedValidityConfig {
        gap_hold_us: 10_000_000,
        silence_limit_us: 30_000_000,
        ..FeedValidityConfig::default()
    });
    let key = VenueSymbol::new(VenueId::BYBIT_LINEAR, Symbol::new("BTCUSDT"));
    gate2.on_disconnect(Some(VenueId::BYBIT_LINEAR), None, t0);
    gate2.on_market_event(
        &snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            1,
            100.0,
            101.0,
            t0 + 2_000_000,
            t0 + 2_000_000,
        ),
        t0 + 2_000_000,
        false,
    );
    assert!(matches!(gate2.state(&key), FeedValidity::Gapped { .. }));

    let mut newly_stale = Vec::new();
    gate2.evaluate_silence(t0 + 10_000_000, &mut newly_stale);
    assert_eq!(gate2.state(&key), FeedValidity::Valid);
    let summary_recovered = gate2.summary(t0 + 10_000_000);
    assert_eq!(summary_recovered.active_fault_count, 0);
    assert_eq!(summary_recovered.max_fault_duration_us, 0);
}

#[test]
fn p2_1_strategy_cancel_requests_skip_already_cancel_pending_orders() {
    struct DuplicateCancelOnDisconnectStrategy {
        cancel_id: OrderId,
        armed: bool,
    }
    impl Strategy for DuplicateCancelOnDisconnectStrategy {
        fn on_market_event(
            &mut self,
            event: &MarketEvent,
            _account: &ports::AccountView,
        ) -> Vec<OrderIntent> {
            if matches!(event, MarketEvent::Disconnect { .. }) {
                self.armed = true;
            }
            Vec::new()
        }
        fn on_execution_event(
            &mut self,
            _event: &ExecutionEvent,
            _account: &ports::AccountView,
        ) -> Vec<OrderIntent> {
            Vec::new()
        }
        fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
            if self.armed {
                self.armed = false;
                vec![self.cancel_id.clone()]
            } else {
                Vec::new()
            }
        }
        fn name(&self) -> &str {
            "dup_cancel_strat"
        }
    }

    let order_id = OrderId("ord-dedup-cancel-1".to_string());
    let mut engine = Engine::new(EngineConfig::default());
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);
    let (mut ingester, consumer) = EventIngester::new(IngestionConfig::default());
    engine.register_event_consumer(consumer);
    engine.register_strategy(DuplicateCancelOnDisconnectStrategy {
        cancel_id: order_id.clone(),
        armed: false,
    });
    engine.set_strategy_venue_mapping(HashMap::from([(
        "dup_cancel_strat".to_string(),
        VenueId::BYBIT_LINEAR,
    )]));

    let now = now_micros();
    ingester
        .ingest(snapshot_with_ts(
            VenueId::BYBIT_LINEAR,
            "BTCUSDT",
            1,
            100.0,
            101.0,
            now,
            now,
        ))
        .unwrap();
    engine.tick().unwrap();

    admit_local_intent(
        &mut engine,
        "cid-dedup-1",
        VenueId::BYBIT_LINEAR,
        "BTCUSDT",
        99,
        "dup_cancel_strat",
        now,
    );
    engine
        .handle_execution_event(&ExecutionEvent::OrderNew {
            order_id: order_id.clone(),
            client_order_id: Some("cid-dedup-1".to_string()),
            account_id: Some(AccountId("acct-test".to_string())),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(Decimal::ONE),
            requested_price: Some(Price(Decimal::from(99))),
            arrival_price: Some(Price(Decimal::from(99))),
            timestamp: now,
            venue: Some(VenueId::BYBIT_LINEAR),
            strategy_id: "dup_cancel_strat".to_string(),
        })
        .unwrap();

    // Disconnect triggers FeedValidityGate cancel-all AND strategy's drain_cancel_requests in the
    // same tick; only ONE ControlCommand::CancelOrders must be dispatched.
    ingester
        .ingest(MarketEvent::Disconnect {
            reason: "bybit gap".to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Some(Symbol::new("BTCUSDT")),
            connection_started_at: None,
        })
        .unwrap();
    engine.tick().unwrap();

    assert!(matches!(
        ctrl_rx.try_recv(),
        Ok(ControlCommand::CancelOrders { .. })
    ));
    assert!(
        ctrl_rx.try_recv().is_err(),
        "strategy cancel request for already CancelPending order must not dispatch duplicate CancelOrders"
    );
}

#[derive(Default, Clone)]
struct OrderOnOldSnapshot(Arc<Mutex<Vec<u64>>>);

impl Strategy for OrderOnOldSnapshot {
    fn on_market_event(
        &mut self,
        event: &MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<OrderIntent> {
        if let MarketEvent::Snapshot(snapshot) = event {
            self.0.lock().unwrap().push(snapshot.sequence);
            if snapshot.sequence == 1 {
                return vec![OrderIntent {
                    time_in_force: hft_core::TimeInForce::IOC,
                    ..test_intent()
                }];
            }
        }
        Vec::new()
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        "test"
    }
}

#[test]
fn mixed_inputs_drop_pre_clear_snapshot_before_book_and_dispatch() {
    let key = VenueSymbol::new(VenueId::MOCK, Symbol::new("BTCUSDT"));
    for (venue, symbol) in [
        (Some(key.venue), Some(&key.symbol)),
        (Some(key.venue), None),
        (None, None),
    ] {
        for fresh_first in [true, false] {
            let mut config = EngineConfig::default();
            config.ingestion.stale_threshold_us = 1_000_000;
            config.intent_max_latency_us = 1_000_000;
            let mut engine = Engine::new(config);
            let (queues, mut worker) = create_execution_queues(ExecutionQueueConfig::default());
            engine.set_execution_queues(queues);
            engine
                .set_intent_execution_limits(
                    Some(100),
                    Some(Decimal::from(1_000_000)),
                    Some(Decimal::from(10)),
                )
                .unwrap();
            let updates = Arc::new(Mutex::new(Vec::new()));
            engine.register_risk_manager(TimestampRecordingRisk {
                updates: updates.clone(),
            });
            let strategy = OrderOnOldSnapshot::default();
            engine.register_strategy(strategy.clone());
            let first = engine.create_event_ingester_pair();
            let second = engine.create_event_ingester_pair();
            let (fresh, old) = if fresh_first {
                (first, second)
            } else {
                (second, first)
            };
            let clear = now_micros();
            let gate = &mut engine.feed_validity;
            gate.trip_external_fault(venue, symbol, clear - gate.config().gap_hold_us);
            let snapshot =
                |seq, recv| snapshot_with_ts(key.venue, "BTCUSDT", seq, 99.0, 100.0, clear, recv);
            // The exchange clock alone cannot distinguish these two inputs.
            old.lock().unwrap().ingest(snapshot(1, clear - 1)).unwrap();
            assert!(gate.clear_external_fault(venue, symbol, clear) > 0);
            assert!(gate.is_faulted(&key));
            fresh.lock().unwrap().ingest(snapshot(2, clear)).unwrap();

            let tick = engine.tick().unwrap();
            let orders = worker.receive_envelopes();
            let seen = strategy.0.lock().unwrap();
            let book = engine.aggregation_engine.canonical_top_n(&key).unwrap();
            let context = format!(
                "{venue:?} {symbol:?} fresh_first={fresh_first} seen={seen:?} orders={} book={}",
                orders.len(),
                book.sequence
            );
            assert_eq!(tick.events_total, 2, "{context}");
            assert_eq!(seen.as_slice(), [2], "{context}");
            assert!(orders.is_empty(), "{context}");
            assert_eq!(updates.lock().unwrap().len(), 1, "{context}");
            assert_eq!(book.sequence, 2, "{context}");
            assert_eq!(
                engine.aggregation_engine.orderbooks[&key].sequence, 2,
                "{context}"
            );
            assert_eq!(
                engine.feed_validity.state(&key),
                FeedValidity::Valid,
                "{context}"
            );
        }
    }
}

#[test]
fn replay_filters_pre_clear_books_before_aggregation_and_keeps_non_book_events() {
    let mut engine = Engine::new(EngineConfig::default());
    let key = VenueSymbol::new(VenueId::MOCK, Symbol::new("BTCUSDT"));
    let clear = 120_000_000;
    engine
        .feed_validity
        .trip_external_fault(None, None, clear - 10_000_000);
    engine.feed_validity.clear_external_fault(None, None, clear);
    let events = vec![
        snapshot_with_ts(key.venue, "BTCUSDT", 2, 99.0, 100.0, clear, clear),
        snapshot_with_ts(key.venue, "BTCUSDT", 1, 98.0, 100.0, clear, clear - 1),
        update_with_ts(key.venue, "BTCUSDT", 3, 98.0, 100.0, clear - 1, clear),
        quote_with_ts(key.venue, "BTCUSDT", 4, 101.0, 100.0, clear, clear - 1),
        MarketEvent::Liquidation(ports::LiquidationEvent {
            symbol: key.symbol.clone(),
            timestamp: clear - 1,
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::ONE),
            raw_side: Side::Sell,
            is_long_liquidation: true,
            source_venue: Some(key.venue),
            timestamps: MarketDataTimestamps::local_only(LocalReceiveTimestamp::new(clear - 1)),
        }),
    ];
    let output = engine
        .step_wire_packet_deterministic(clear, events, |_| vec![])
        .unwrap();
    assert_eq!(output.events_applied, 2);
    assert_eq!(output.entered_crossed, 0);
    assert_eq!(
        engine
            .aggregation_engine
            .canonical_top_n(&key)
            .unwrap()
            .sequence,
        2
    );
    assert_eq!(engine.feed_validity.state(&key), FeedValidity::Valid);
    let disconnect = MarketEvent::Disconnect {
        reason: "feed lost".to_string(),
        source_venue: Some(key.venue),
        symbol: Some(key.symbol),
        connection_started_at: None,
    };
    assert!(!engine
        .feed_validity
        .should_drop_pre_recovery_event(&disconnect, clear - 1));
}
