use crate::aggregation::TopNSnapshot;
use crate::markouts::{
    compute_own_order_excluded_bbo, compute_own_order_excluded_microprice, FillMarkoutSnapshot,
    FillMarkoutTracker, MarkoutFillInput, MARKOUT_HORIZONS_US, MAX_PENDING_MARKOUT_FILLS,
    STALE_MARKOUT_EXPIRY_US,
};
use crate::telemetry::{create_telemetry_event_ring, MarkoutTelemetryAtomic, TelemetryEventRecord};
use crate::{
    create_execution_queues, AccountLedger, Engine, EngineConfig, ExecutionQueueConfig,
    LedgerAction,
};
use hft_core::{
    AccountId, AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity,
    Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use ports::{
    BookLevel, ExecutionEvent, MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope,
    OrderIntentLifecycle,
};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn dec(raw: &str) -> Decimal {
    Decimal::from_str(raw).expect("valid decimal")
}

fn sym(raw: &str) -> Symbol {
    Symbol::new(raw)
}

fn make_book(
    symbol: &str,
    ts_us: Timestamp,
    bids: &[(f64, f64)],
    asks: &[(f64, f64)],
    is_synthetic: bool,
) -> TopNSnapshot {
    let mut snap = TopNSnapshot::new(sym(symbol), bids.len().max(asks.len()).max(16));
    snap.update_from_snapshot(&MarketSnapshot {
        symbol: sym(symbol),
        timestamp: ts_us,
        bids: bids
            .iter()
            .map(|&(p, q)| BookLevel::new_unchecked(p, q))
            .collect(),
        asks: asks
            .iter()
            .map(|&(p, q)| BookLevel::new_unchecked(p, q))
            .collect(),
        sequence: ts_us.max(1),
        source_venue: Some(VenueId::BYBIT),
        timestamps: Default::default(),
        provider_identity: None,
        is_synthetic,
    });
    snap
}

fn make_market_snapshot(
    symbol: &str,
    venue: VenueId,
    ts_us: Timestamp,
    seq: u64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: sym(symbol),
        timestamp: ts_us,
        bids: bids
            .iter()
            .map(|&(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        asks: asks
            .iter()
            .map(|&(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        sequence: seq,
        source_venue: Some(venue),
        timestamps: Default::default(),
        provider_identity: None,
        is_synthetic: false,
    })
}

fn make_limit_envelope(
    client_id: &str,
    venue: VenueId,
    symbol: &str,
    side: Side,
    price: &str,
    qty: &str,
    tif: TimeInForce,
) -> OrderIntentEnvelope {
    OrderIntentEnvelope {
        intent: OrderIntent {
            symbol: sym(symbol),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Spot,
            compliance_context: ComplianceContext::default(),
            side,
            quantity: Quantity(dec(qty)),
            order_type: OrderType::Limit,
            price: Some(Price(dec(price))),
            time_in_force: tif,
            strategy_id: "markout_test".to_string(),
            target_venue: Some(venue),
        },
        lifecycle: OrderIntentLifecycle {
            created_ts: 1_000,
            valid_until: u64::MAX,
            ..Default::default()
        },
        client_order_id: client_id.to_string(),
        account_id: None,
        price_reference: None,
        source_book_identity: None,
    }
}

struct TestOrderSpec<'a> {
    client_id: &'a str,
    order_id: &'a str,
    venue: VenueId,
    symbol: &'a str,
    side: Side,
    price: &'a str,
    qty: &'a str,
    tif: TimeInForce,
    ack: bool,
}

fn submit_and_ack(ledger: &mut AccountLedger, spec: TestOrderSpec<'_>) {
    let env = make_limit_envelope(
        spec.client_id,
        spec.venue,
        spec.symbol,
        spec.side,
        spec.price,
        spec.qty,
        spec.tif,
    );
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: 1_000,
        })
        .expect("submit order");
    if spec.ack {
        ledger
            .apply(LedgerAction::AckOrder {
                order_id: OrderId(spec.order_id.to_string()),
                client_order_id: Some(spec.client_id.to_string()),
                account_id: None,
                venue: Some(spec.venue),
                symbol: sym(spec.symbol),
                side: spec.side,
                quantity: Quantity(dec(spec.qty)),
                requested_price: Some(Price(dec(spec.price))),
                strategy_id: "markout_test".to_string(),
                is_venue_ack: true,
                timestamp_us: 1_100,
            })
            .expect("ack order");
    }
}

#[test]
fn own_order_excluded_microprice_partial_full_top16_exhaustion_and_filtering() {
    let mut ledger = AccountLedger::with_cash_balance(dec("100000"));
    let book = make_book(
        "BTCUSDT",
        10_000,
        &[(100.0, 10.0), (99.0, 4.0)],
        &[(101.0, 2.0), (102.0, 5.0)],
        false,
    );

    // Baseline without own orders: (100 * 2 + 101 * 10) / 12 = 1210 / 12
    let raw_micro = compute_own_order_excluded_microprice(VenueId::BYBIT, &book, &ledger)
        .expect("valid baseline microprice");
    assert_eq!(raw_micro.round_dp(6), dec("100.833333"));

    // 1. Own resting Buy partially occupies Top-1 bid (8 of 10):
    // adj_bid = (100, 2), adj_ask = (101, 2) -> microprice shifts cleanly down to 100.5.
    submit_and_ack(
        &mut ledger,
        TestOrderSpec {
            client_id: "cid-b1",
            order_id: "oid-b1",
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "100",
            qty: "8",
            tif: TimeInForce::PostOnly,
            ack: true,
        },
    );
    let partial_micro = compute_own_order_excluded_microprice(VenueId::BYBIT, &book, &ledger)
        .expect("partial microprice");
    assert_eq!(partial_micro, dec("100.5"));

    // 2. Second resting GTC Buy at same Top-1 level consumes remaining 2 (total 10 == 100% Top-1):
    // Top-1 bid is skipped and Top-2 bid (99, 4) becomes effective best bid.
    // microprice = (99 * 2 + 101 * 4) / 6 = 602 / 6 = 100.333333...
    submit_and_ack(
        &mut ledger,
        TestOrderSpec {
            client_id: "cid-b2",
            order_id: "oid-b2",
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "100",
            qty: "2",
            tif: TimeInForce::GTC,
            ack: true,
        },
    );
    let (bp, bq, ap, aq) =
        compute_own_order_excluded_bbo(VenueId::BYBIT, &book, &ledger).expect("top2 bbo");
    assert_eq!(
        (bp.0, bq.0, ap.0, aq.0),
        (dec("99"), dec("4"), dec("101"), dec("2"))
    );
    let skipped_micro = compute_own_order_excluded_microprice(VenueId::BYBIT, &book, &ledger)
        .expect("skipped microprice");
    assert_eq!(skipped_micro.round_dp(6), dec("100.333333"));

    // 3. PendingNew, IOC, opposite-symbol, and opposite-venue orders are NEVER subtracted.
    let mut filter_ledger = AccountLedger::with_cash_balance(dec("100000"));
    submit_and_ack(
        &mut filter_ledger,
        TestOrderSpec {
            client_id: "cid-pending",
            order_id: "oid-pending",
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "100",
            qty: "10",
            tif: TimeInForce::PostOnly,
            ack: false,
        },
    );
    submit_and_ack(
        &mut filter_ledger,
        TestOrderSpec {
            client_id: "cid-ioc",
            order_id: "oid-ioc",
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "100",
            qty: "10",
            tif: TimeInForce::IOC,
            ack: true,
        },
    );
    submit_and_ack(
        &mut filter_ledger,
        TestOrderSpec {
            client_id: "cid-other-sym",
            order_id: "oid-other-sym",
            venue: VenueId::BYBIT,
            symbol: "ETHUSDT",
            side: Side::Buy,
            price: "100",
            qty: "10",
            tif: TimeInForce::GTC,
            ack: true,
        },
    );
    submit_and_ack(
        &mut filter_ledger,
        TestOrderSpec {
            client_id: "cid-other-venue",
            order_id: "oid-other-venue",
            venue: VenueId::BINANCE,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "100",
            qty: "10",
            tif: TimeInForce::GTC,
            ack: true,
        },
    );
    let filtered_micro =
        compute_own_order_excluded_microprice(VenueId::BYBIT, &book, &filter_ledger)
            .expect("unsubtracted microprice");
    assert_eq!(filtered_micro, raw_micro);

    // 4. Own resting Sell occupies all Top-1..Top-16 asks (even with a 17th level present) -> None.
    let bids_17: Vec<(f64, f64)> = (0..17).map(|i| (100.0 - i as f64, 5.0)).collect();
    let asks_17: Vec<(f64, f64)> = (0..17).map(|i| (101.0 + i as f64, 5.0)).collect();
    let deep_book = make_book("BTCUSDT", 20_000, &bids_17, &asks_17, false);
    let mut sell_ledger = AccountLedger::with_cash_balance(dec("500000"));
    for i in 0..16 {
        let px = format!("{}", 101 + i);
        let cid = format!("cid-s{i}");
        let oid = format!("oid-s{i}");
        submit_and_ack(
            &mut sell_ledger,
            TestOrderSpec {
                client_id: &cid,
                order_id: &oid,
                venue: VenueId::BYBIT,
                symbol: "BTCUSDT",
                side: Side::Sell,
                price: &px,
                qty: "5",
                tif: TimeInForce::PostOnly,
                ack: true,
            },
        );
    }
    assert_eq!(
        compute_own_order_excluded_microprice(VenueId::BYBIT, &deep_book, &sell_ledger),
        None,
        "exhausting Top-1..Top-16 asks must fail closed with None"
    );

    // 5. Synthetic or crossed books return None.
    let synthetic_book = make_book("BTCUSDT", 30_000, &[(100.0, 5.0)], &[(101.0, 5.0)], true);
    assert_eq!(
        compute_own_order_excluded_microprice(VenueId::BYBIT, &synthetic_book, &filter_ledger),
        None
    );
    let crossed_book = make_book("BTCUSDT", 30_000, &[(101.0, 5.0)], &[(100.0, 5.0)], false);
    assert_eq!(
        compute_own_order_excluded_microprice(VenueId::BYBIT, &crossed_book, &filter_ledger),
        None
    );
    let locked_book = make_book("BTCUSDT", 30_000, &[(100.0, 5.0)], &[(100.0, 5.0)], false);
    assert_eq!(
        compute_own_order_excluded_microprice(VenueId::BYBIT, &locked_book, &filter_ledger),
        None
    );
}

fn symmetric_book(symbol: &str, ts_us: Timestamp, mid: f64, qty: f64) -> TopNSnapshot {
    make_book(
        symbol,
        ts_us,
        &[(mid - 0.05, qty)],
        &[(mid + 0.05, qty)],
        false,
    )
}

#[test]
fn multi_horizon_net_of_fee_buy_sell_and_maker_rebate_exact_bps() {
    let ledger = AccountLedger::with_cash_balance(dec("100000"));
    let mut matured = Vec::new();

    // Buy fill at 100.0 with 5.5 bps taker fee (0.055 USDT on 1.0 qty = 100 notional).
    // Microprices at [0,1,2,4,8,16]s: 100.0, 100.1, 100.2, 100.4, 99.8, 100.5.
    // Expected net bps: [-5.5, 4.5, 14.5, 34.5, -25.5, 44.5].
    let mut buy_tracker = FillMarkoutTracker::new();
    let t0 = 10_000_000_u64;
    let b0 = symmetric_book("BTCUSDT", t0, 100.0, 10.0);
    assert!(buy_tracker.on_fill(
        MarkoutFillInput {
            order_id: OrderId("ord-buy-1".into()),
            fill_id: "fill-buy-1".into(),
            venue: VenueId::BYBIT,
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            fill_price: Price(dec("100.0")),
            fill_qty: Quantity(dec("1.0")),
            fee_quote: dec("0.055"),
            fill_ts_us: t0,
        },
        Some(&b0),
        &ledger,
    ));

    let path = [
        (MARKOUT_HORIZONS_US[1], 100.1),
        (MARKOUT_HORIZONS_US[2], 100.2),
        (MARKOUT_HORIZONS_US[3], 100.4),
        (MARKOUT_HORIZONS_US[4], 99.8),
        (MARKOUT_HORIZONS_US[5], 100.5),
    ];
    for (idx, (offset_us, mid)) in path.into_iter().enumerate() {
        let ts = t0 + offset_us;
        let book = symmetric_book("BTCUSDT", ts, mid, 10.0);
        let count = buy_tracker.on_book_update(VenueId::BYBIT, &book, &ledger, ts, &mut matured);
        if idx < 4 {
            assert_eq!(count, 0, "must not commit before 16s horizon");
            assert_eq!(buy_tracker.cumulative_snapshot(), None);
        } else {
            assert_eq!(count, 1);
        }
    }

    let snap = buy_tracker
        .cumulative_snapshot()
        .expect("matured buy markout snapshot");
    assert_eq!(
        snap,
        FillMarkoutSnapshot {
            h0s: "-5.5".to_string(),
            h1s: "4.5".to_string(),
            h2s: "14.5".to_string(),
            h4s: "34.5".to_string(),
            h8s: "-25.5".to_string(),
            h16s: "44.5".to_string(),
            sample_count: 1,
        }
    );

    // Sell fill at 100.0 with -1.0 bps maker rebate (-0.01 USDT on 100 notional).
    // Gross bps on Sell = ((fill_price - mark_px) / fill_price) * 10_000.
    // Price path: [100.0, 100.1, 100.2, 100.4, 99.8, 100.5]
    // Gross bps:  [0, -10, -20, -40, +20, -50]
    // Net bps (- (-1.0) => +1.0): [1, -9, -19, -39, 21, -49].
    let mut sell_tracker = FillMarkoutTracker::new();
    matured.clear();
    assert!(sell_tracker.on_fill(
        MarkoutFillInput {
            order_id: OrderId("ord-sell-1".into()),
            fill_id: "fill-sell-1".into(),
            venue: VenueId::BYBIT,
            symbol: sym("BTCUSDT"),
            side: Side::Sell,
            fill_price: Price(dec("100.0")),
            fill_qty: Quantity(dec("1.0")),
            fee_quote: dec("-0.01"),
            fill_ts_us: t0,
        },
        Some(&b0),
        &ledger,
    ));
    for (offset_us, mid) in path {
        let ts = t0 + offset_us;
        let book = symmetric_book("BTCUSDT", ts, mid, 10.0);
        sell_tracker.on_book_update(VenueId::BYBIT, &book, &ledger, ts, &mut matured);
    }
    let sell_snap = sell_tracker
        .cumulative_snapshot()
        .expect("matured sell markout snapshot");
    assert_eq!(
        sell_snap,
        FillMarkoutSnapshot {
            h0s: "1".to_string(),
            h1s: "-9".to_string(),
            h2s: "-19".to_string(),
            h4s: "-39".to_string(),
            h8s: "21".to_string(),
            h16s: "-49".to_string(),
            sample_count: 1,
        }
    );
}

#[test]
fn unbiased_cohort_excludes_partially_matured_fill_until_16s_and_excludes_own_resting_bid() {
    let mut ledger = AccountLedger::with_cash_balance(dec("100000"));
    let mut tracker = FillMarkoutTracker::new();
    let mut matured = Vec::new();

    // Place a huge own resting Buy at Top-1 bid (99.95, qty=90) while public qty at 99.95 is 100
    // (leaving public adj_bid_qty=10) and ask is 100.05 x 10.
    // Without own-order exclusion, microprice would be (99.95*10 + 100.05*100)/110 = 100.040909 (+4.09 bps inflation!).
    // With own-order exclusion, adj_bid_qty=10, adj_ask_qty=10 => exact microprice = 100.0!
    submit_and_ack(
        &mut ledger,
        TestOrderSpec {
            client_id: "cid-passive",
            order_id: "oid-passive",
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: "99.95",
            qty: "90",
            tif: TimeInForce::PostOnly,
            ack: true,
        },
    );

    let book_with_own = |ts_us: Timestamp| {
        make_book(
            "BTCUSDT",
            ts_us,
            &[(99.95, 100.0), (99.90, 20.0)],
            &[(100.05, 10.0)],
            false,
        )
    };

    // Fill A at t = 0s, price = 100.0, 0 fee, constant own-excluded microprice 100.0 -> all 0 bps.
    let t0 = 1_000_000_u64;
    let b0 = book_with_own(t0);
    assert!(tracker.on_fill(
        MarkoutFillInput {
            order_id: OrderId("ord-a".into()),
            fill_id: "fill-a".into(),
            venue: VenueId::BYBIT,
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            fill_price: Price(dec("100.0")),
            fill_qty: Quantity(dec("1.0")),
            fee_quote: Decimal::ZERO,
            fill_ts_us: t0,
        },
        Some(&b0),
        &ledger,
    ));

    // Advance Fill A through 1s, 2s, 4s, 8s with own resting bid present (still exact 100.0).
    for offset in [1_000_000, 2_000_000, 4_000_000, 8_000_000] {
        let ts = t0 + offset;
        let b = book_with_own(ts);
        assert_eq!(
            tracker.on_book_update(VenueId::BYBIT, &b, &ledger, ts, &mut matured),
            0
        );
    }

    // Fill B arrives at t = 13s at fill_price = 100.0; at t = 16s Fill B is only at t+3s (unmatured!).
    // Fill B has +20 bps move after Fill A matures so we verify Fill A is NOT skewed by Fill B's h0s..h2s.
    let tb = t0 + 13_000_000;
    let b_fill_b = symmetric_book("BTCUSDT", tb, 100.2, 10.0); // h0s = +20 bps for Fill B
    assert!(tracker.on_fill(
        MarkoutFillInput {
            order_id: OrderId("ord-b".into()),
            fill_id: "fill-b".into(),
            venue: VenueId::BYBIT,
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            fill_price: Price(dec("100.0")),
            fill_qty: Quantity(dec("1.0")),
            fee_quote: Decimal::ZERO,
            fill_ts_us: tb,
        },
        Some(&b_fill_b),
        &ledger,
    ));

    // At t = 14s (tb+1s), t = 15s (tb+2s): Fill B samples h1s/h2s at +20 bps; Fill A not yet at 16s.
    for ts in [t0 + 14_000_000, t0 + 15_000_000] {
        let b = symmetric_book("BTCUSDT", ts, 100.2, 10.0);
        assert_eq!(
            tracker.on_book_update(VenueId::BYBIT, &b, &ledger, ts, &mut matured),
            0
        );
    }
    assert_eq!(tracker.cumulative_snapshot(), None);

    // At t = 16s (Fill A matures at own-excluded microprice 100.0; Fill B is at t+3s, unmatured!).
    let b16 = book_with_own(t0 + 16_000_000);
    assert_eq!(
        tracker.on_book_update(VenueId::BYBIT, &b16, &ledger, t0 + 16_000_000, &mut matured),
        1
    );
    let snap_a_only = tracker.cumulative_snapshot().expect("Fill A matured");
    assert_eq!(
        snap_a_only,
        FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "0".to_string(),
            h2s: "0".to_string(),
            h4s: "0".to_string(),
            h8s: "0".to_string(),
            h16s: "0".to_string(),
            sample_count: 1,
        },
        "Fill A snapshot must be 0 bps across all horizons (own resting bid excluded, Fill B excluded)"
    );

    // Now mature Fill B at tb+4s (17s), tb+8s (21s), tb+16s (29s) at microprice 100.2 (+20 bps).
    for offset in [4_000_000, 8_000_000, 16_000_000] {
        let ts = tb + offset;
        let b = symmetric_book("BTCUSDT", ts, 100.2, 10.0);
        tracker.on_book_update(VenueId::BYBIT, &b, &ledger, ts, &mut matured);
    }
    let snap_ab = tracker.cumulative_snapshot().expect("Fill A + Fill B");
    assert_eq!(
        snap_ab,
        FillMarkoutSnapshot {
            h0s: "10".to_string(),
            h1s: "10".to_string(),
            h2s: "10".to_string(),
            h4s: "10".to_string(),
            h8s: "10".to_string(),
            h16s: "10".to_string(),
            sample_count: 2,
        }
    );
}

#[test]
fn overflow_eviction_and_stale_expiry_never_grow_unbounded_or_fabricate_zeros() {
    let ledger = AccountLedger::with_cash_balance(dec("100000"));
    let mut tracker = FillMarkoutTracker::new();
    let t0 = 5_000_000_u64;
    let valid_book = symmetric_book("BTCUSDT", t0, 100.0, 10.0);

    for i in 0..(MAX_PENDING_MARKOUT_FILLS + 25) {
        assert!(tracker.on_fill(
            MarkoutFillInput {
                order_id: OrderId(format!("ord-{i}")),
                fill_id: format!("fill-{i}"),
                venue: VenueId::BYBIT,
                symbol: sym("BTCUSDT"),
                side: Side::Buy,
                fill_price: Price(dec("100.0")),
                fill_qty: Quantity(dec("1.0")),
                fee_quote: Decimal::ZERO,
                fill_ts_us: t0 + i as u64,
            },
            Some(&valid_book),
            &ledger,
        ));
    }
    assert_eq!(tracker.pending_len(), MAX_PENDING_MARKOUT_FILLS);
    assert_eq!(tracker.overflow_evicted_count(), 25);

    // Advance past 60s stale grace window with crossed/invalid book -> all stale fills drop cleanly.
    let mut matured = Vec::new();
    let stale_ts = t0 + (MAX_PENDING_MARKOUT_FILLS as u64) + STALE_MARKOUT_EXPIRY_US + 1_000_000;
    let invalid_book = make_book("BTCUSDT", stale_ts, &[(101.0, 5.0)], &[(100.0, 5.0)], false);
    assert_eq!(
        tracker.on_book_update(
            VenueId::BYBIT,
            &invalid_book,
            &ledger,
            stale_ts,
            &mut matured
        ),
        0
    );
    assert_eq!(tracker.pending_len(), 0);
    assert_eq!(
        tracker.dropped_stale_count(),
        MAX_PENDING_MARKOUT_FILLS as u64
    );
    assert_eq!(tracker.cumulative_snapshot(), None);
    assert!(matured.is_empty());
}

#[test]
fn engine_live_tick_and_deterministic_replay_wire_markouts_telemetry_and_event_ring() {
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    let mut engine = Engine::new_deterministic(cfg.clone(), 1_000_000);
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let telemetry = engine.telemetry();
    let (producer, mut consumer) = create_telemetry_event_ring(64, Arc::clone(&telemetry));
    engine.set_telemetry_event_producer(producer);

    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    // Seed book at t = 1_000_000 (mid = 100.0).
    let t0 = 1_000_000_u64;
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    engine.tick().unwrap();

    // Submit Buy order + venue ack + Fill + FeeCharged (5.5 bps fee = 0.055 USDT on 100 notional).
    let env = make_limit_envelope(
        "cid-e2e-1",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-e2e-1".into()),
            client_order_id: Some("cid-e2e-1".into()),
            account_id: Some(AccountId("acct-e2e".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .expect("send OrderNew");
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-e2e-1".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-e2e-1".to_string(),
        })
        .expect("send Fill");
    worker_queues
        .send_event(ExecutionEvent::FeeCharged {
            order_id: OrderId("oid-e2e-1".into()),
            amount: dec("0.055"),
            timestamp: t0,
            fill_id: "fill-e2e-1".to_string(),
        })
        .expect("send FeeCharged");
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);
    assert_eq!(telemetry.fill_markouts.snapshot(), None);

    // Feed book progression at 1s, 2s, 4s, 8s, 16s.
    let steps = [
        (2_u64, 1_000_000_u64, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.35", "100.45"),
        (5, 8_000_000, "99.75", "99.85"),
        (6, 16_000_000, "100.45", "100.55"),
    ];
    for (seq, offset, bid, ask) in steps {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    let expected = FillMarkoutSnapshot {
        h0s: "-5.5".to_string(),
        h1s: "4.5".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 1,
    };
    assert_eq!(engine.fill_markout_snapshot(), Some(expected.clone()));
    assert_eq!(telemetry.fill_markouts.snapshot(), Some(expected.clone()));
    assert_eq!(engine.drain_fill_markout_window(), Some(expected.clone()));
    assert_eq!(engine.drain_fill_markout_window(), None);
    assert_eq!(engine.fill_markout_snapshot(), Some(expected.clone()));

    let mut records = Vec::new();
    consumer.drain_batch(&mut records, 32);
    assert!(records.iter().any(|rec| matches!(
        rec,
        TelemetryEventRecord::FillMarkout {
            order_id,
            fill_id,
            h0s,
            h16s,
            ..
        } if order_id == "oid-e2e-1" && fill_id == "fill-e2e-1" && h0s == "-5.5" && h16s == "44.5"
    )));

    // Deterministic replay step_wire_packet_deterministic produces the exact same markouts!
    let mut replay_engine = Engine::new_deterministic(cfg, t0);
    replay_engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let env_replay = make_limit_envelope(
        "cid-replay-1",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    replay_engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_replay,
            timestamp_us: t0,
        })
        .unwrap();
    replay_engine
        .step_wire_packet_deterministic(
            t0,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-replay-1".into()),
                        client_order_id: Some("cid-replay-1".into()),
                        account_id: Some(AccountId("acct-replay".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("1.0")),
                        requested_price: Some(Price(dec("100.0"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::Fill {
                        order_id: OrderId("oid-replay-1".into()),
                        price: Price(dec("100.0")),
                        quantity: Quantity(dec("1.0")),
                        timestamp: t0,
                        fill_id: "fill-replay-1".to_string(),
                    },
                    ExecutionEvent::FeeCharged {
                        order_id: OrderId("oid-replay-1".into()),
                        amount: dec("0.055"),
                        timestamp: t0,
                        fill_id: "fill-replay-1".to_string(),
                    },
                ]
            },
        )
        .unwrap();
    for (seq, offset, bid, ask) in steps {
        replay_engine
            .step_wire_packet_deterministic(
                t0 + offset,
                vec![make_market_snapshot(
                    "BTCUSDT",
                    VenueId::BYBIT,
                    t0 + offset,
                    seq,
                    &[(bid, "10")],
                    &[(ask, "10")],
                )],
                |_| Vec::new(),
            )
            .unwrap();
    }
    assert_eq!(replay_engine.fill_markout_snapshot(), Some(expected));
}

#[test]
fn markout_telemetry_atomic_is_tear_free_under_concurrent_publish() {
    let atomic = Arc::new(MarkoutTelemetryAtomic::default());
    let done = Arc::new(AtomicBool::new(false));
    let reader_atomic = Arc::clone(&atomic);
    let reader_done = Arc::clone(&done);

    let reader = std::thread::spawn(move || {
        let mut observed = 0_u64;
        while !reader_done.load(Ordering::Acquire) {
            if let Some(snap) = reader_atomic.snapshot() {
                // Every published frame sets all 6 horizons equal to sample_count.
                let expected = snap.sample_count.to_string();
                assert_eq!(snap.h0s, expected);
                assert_eq!(snap.h1s, expected);
                assert_eq!(snap.h2s, expected);
                assert_eq!(snap.h4s, expected);
                assert_eq!(snap.h8s, expected);
                assert_eq!(snap.h16s, expected);
                observed += 1;
            }
        }
        observed
    });

    for n in 1..=2_000_u64 {
        let v = Decimal::from(n);
        atomic.publish([v, v, v, v, v, v], n);
    }
    done.store(true, Ordering::Release);
    let _ = reader.join().expect("reader thread clean");
    let final_snap = atomic.snapshot().expect("final snapshot");
    assert_eq!(final_snap.sample_count, 2_000);
    assert_eq!(final_snap.h16s, "2000");
}

struct ClockedNoopStrategy {
    interval_us: u64,
}

impl ports::Strategy for ClockedNoopStrategy {
    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(self.interval_us)
    }

    fn name(&self) -> &str {
        "clocked_noop"
    }
}

fn make_16_level_snapshot(
    symbol: &str,
    venue: VenueId,
    ts_us: u64,
    seq: u64,
    top_bid: i64,
    top_ask: i64,
) -> MarketEvent {
    let bids: Vec<BookLevel> = (0..16_i64)
        .map(|i| BookLevel {
            price: Price(Decimal::from(top_bid - i)),
            quantity: Quantity(Decimal::from(5)),
        })
        .collect();
    let asks: Vec<BookLevel> = (0..16_i64)
        .map(|i| BookLevel {
            price: Price(Decimal::from(top_ask + i)),
            quantity: Quantity(Decimal::from(5)),
        })
        .collect();
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: sym(symbol),
        timestamp: ts_us,
        bids,
        asks,
        sequence: seq,
        source_venue: Some(venue),
        timestamps: hft_core::MarketDataTimestamps::default(),
        provider_identity: None,
        is_synthetic: false,
    })
}

fn submit_resting_buy_in_engine(
    engine: &mut Engine,
    cid: &str,
    oid: &str,
    price: i64,
    qty: &str,
    _ts_us: u64,
) {
    let price_str = price.to_string();
    submit_and_ack(
        &mut engine.account_ledger,
        TestOrderSpec {
            client_id: cid,
            order_id: oid,
            venue: VenueId::BYBIT,
            symbol: "BTCUSDT",
            side: Side::Buy,
            price: &price_str,
            qty,
            tif: TimeInForce::PostOnly,
            ack: true,
        },
    );
}

#[test]
fn engine_canonical_top16_resolves_level_11_even_when_config_top_n_is_truncated() {
    let t0 = 1_765_000_000_000_000_u64;
    for top_n in [10_usize, 1_usize] {
        let mut cfg = EngineConfig {
            top_n,
            ..EngineConfig::default()
        };
        cfg.ingestion.stale_threshold_us = u64::MAX;
        cfg.feed_validity.silence_limit_us = u64::MAX;
        cfg.feed_validity.stale_age_us = u64::MAX;

        let mut engine = Engine::new(cfg);
        engine.set_account_ledger(AccountLedger::with_cash_balance(dec("500000")));
        let ingester = engine.create_event_ingester_pair();
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);

        // Place own resting PostOnly buys covering 100% of Top-1..Top-10 bids (100..=91).
        for lvl in 0..10_i64 {
            submit_resting_buy_in_engine(
                &mut engine,
                &format!("cid-rest-{top_n}-{lvl}"),
                &format!("oid-rest-{top_n}-{lvl}"),
                100 - lvl,
                "5",
                t0,
            );
        }

        // Submit the order that will be filled at 100.0.
        let fill_env = make_limit_envelope(
            "cid-fill-top16",
            VenueId::BYBIT,
            "BTCUSDT",
            Side::Buy,
            "100",
            "1",
            TimeInForce::IOC,
        );
        engine
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: fill_env,
                timestamp_us: t0,
            })
            .unwrap();

        // Feed 16-level snapshot: bids 100..=85 (qty 5), asks 101..=116 (qty 5).
        // Published orderbooks are truncated to top_n (10 or 1), while canonical_books retains all 16.
        ingester
            .lock()
            .unwrap()
            .ingest(make_16_level_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                100,
                101,
            ))
            .unwrap();
        engine.tick().unwrap();

        let key = hft_core::VenueSymbol::new(VenueId::BYBIT, sym("BTCUSDT"));
        assert_eq!(
            engine.aggregation_engine.orderbooks[&key].bid_prices.len(),
            top_n
        );

        // Fill at t0: Top-1..10 bids (100..91) are own orders -> canonical Top-16 resolves
        // level 11 bid (90 x 5) + best ask (101 x 5) -> microprice = (90*5 + 101*5)/10 = 95.5
        // gross h0s = ((95.5 - 100) / 100) * 10_000 = -450 bps.
        worker_queues
            .send_event(ExecutionEvent::OrderNew {
                order_id: OrderId("oid-fill-top16".into()),
                client_order_id: Some("cid-fill-top16".into()),
                account_id: Some(AccountId("acct-top16".into())),
                symbol: sym("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(dec("1")),
                requested_price: Some(Price(dec("100"))),
                arrival_price: None,
                timestamp: t0,
                venue: Some(VenueId::BYBIT),
                strategy_id: "markout_test".to_string(),
            })
            .unwrap();
        worker_queues
            .send_event(ExecutionEvent::Fill {
                order_id: OrderId("oid-fill-top16".into()),
                price: Price(dec("100")),
                quantity: Quantity(dec("1")),
                timestamp: t0,
                fill_id: "fill-top16-1".to_string(),
            })
            .unwrap();
        engine.tick().unwrap();
        assert_eq!(
            engine.pending_fill_markout_count(),
            1,
            "canonical Top-16 must recover level 11 even when EngineConfig.top_n={top_n}"
        );

        // At t0 + 1s, send a newer Quote overlay (seq 2 >= canonical seq 1) moving best ask to 102
        // while keeping bid 100 x 5 (covered by own order). top16_for_markout merges Quote ask 102
        // with canonical level-11 bid 90 x 5 -> microprice = 96.0 (-400 bps)!
        ingester
            .lock()
            .unwrap()
            .ingest(MarketEvent::Quote(ports::TopOfBook {
                symbol: sym("BTCUSDT"),
                timestamp: t0 + 1_000_000,
                bid: BookLevel {
                    price: Price(dec("100")),
                    quantity: Quantity(dec("5")),
                },
                ask: BookLevel {
                    price: Price(dec("102")),
                    quantity: Quantity(dec("5")),
                },
                sequence: 2,
                source_venue: Some(VenueId::BYBIT),
                timestamps: hft_core::MarketDataTimestamps::default(),
            }))
            .unwrap();
        engine.tick().unwrap();

        // Advance through 16s with 16-level snapshots keeping bids 100..=85 and moving asks to 103..=118
        // -> own bids 100..=91 excluded -> bid 90 x 5 + ask 103 x 5 -> microprice = 96.5 (-350 bps).
        for (seq, offset) in [
            (3_u64, 2_000_000_u64),
            (4, 4_000_000),
            (5, 8_000_000),
            (6, 16_000_000),
        ] {
            ingester
                .lock()
                .unwrap()
                .ingest(make_16_level_snapshot(
                    "BTCUSDT",
                    VenueId::BYBIT,
                    t0 + offset,
                    seq,
                    100,
                    103,
                ))
                .unwrap();
            engine.tick().unwrap();
        }

        let snap = engine
            .fill_markout_snapshot()
            .expect("matured snapshot via canonical Top-16");
        assert_eq!(snap.sample_count, 1);
        assert_eq!(snap.h0s, "-450");
        assert_eq!(snap.h1s, "-400");
        assert_eq!(snap.h2s, "-350");
        assert_eq!(snap.h16s, "-350");
    }
}

#[test]
fn batched_engine_tick_uses_fill_time_h0_microprice_and_fails_closed_on_future_only_book() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;

    // Part 1: Single batched Engine::tick advances book t0 -> t0+1s -> t0+2s in Phase 1
    // BEFORE Phase 2 drains Fill(t0). h0 MUST use t0 (0 bps), NOT t0+2s (+20 bps)!
    let mut engine = Engine::new(cfg.clone());
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let env = make_limit_envelope(
        "cid-batch-1",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    // Queue THREE book snapshots into Phase 1 AND Fill(t0) into Phase 2 for ONE tick().
    {
        let mut guard = ingester.lock().unwrap();
        guard
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            ))
            .unwrap();
        guard
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 1_000_000,
                2,
                &[("100.05", "10")],
                &[("100.15", "10")],
            ))
            .unwrap();
        guard
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 2_000_000,
                3,
                &[("100.15", "10")],
                &[("100.25", "10")],
            ))
            .unwrap();
    }
    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-batch-1".into()),
            client_order_id: Some("cid-batch-1".into()),
            account_id: Some(AccountId("acct-batch".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-batch-1".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-batch-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);

    for (seq, offset, bid, ask) in [
        (4_u64, 4_000_000_u64, "100.35", "100.45"),
        (5, 8_000_000, "99.75", "99.85"),
        (6, 16_000_000, "100.45", "100.55"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    let snap = engine
        .fill_markout_snapshot()
        .expect("batched fill must mature with exact historical h0");
    assert_eq!(
        snap,
        FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "40".to_string(),
            h8s: "-20".to_string(),
            h16s: "50".to_string(),
            sample_count: 1,
        }
    );

    // Part 2: Only a future book (t0 + 2s) exists when Fill(t0) arrives -> MUST fail closed.
    let mut future_only = Engine::new(cfg);
    future_only.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester2 = future_only.create_event_ingester_pair();
    let (eq2, mut wq2) = create_execution_queues(ExecutionQueueConfig::default());
    future_only.set_execution_queues(eq2);

    let env2 = make_limit_envelope(
        "cid-future-only",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    future_only
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env2,
            timestamp_us: t0,
        })
        .unwrap();
    ingester2
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 2_000_000,
            1,
            &[("100.15", "10")],
            &[("100.25", "10")],
        ))
        .unwrap();
    wq2.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-future-only".into()),
        client_order_id: Some("cid-future-only".into()),
        account_id: Some(AccountId("acct-future".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1.0")),
        requested_price: Some(Price(dec("100.0"))),
        arrival_price: None,
        timestamp: t0,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    wq2.send_event(ExecutionEvent::Fill {
        order_id: OrderId("oid-future-only".into()),
        price: Price(dec("100.0")),
        quantity: Quantity(dec("1.0")),
        timestamp: t0,
        fill_id: "fill-future-only".to_string(),
    })
    .unwrap();
    future_only.tick().unwrap();
    assert_eq!(future_only.pending_fill_markout_count(), 0);
    assert_eq!(future_only.markout_unmeasurable_h0_count(), 1);
    assert_eq!(future_only.fill_markout_snapshot(), None);
}

#[test]
fn late_fee_charged_after_16s_maturation_adjusts_all_horizons_and_republishes_telemetry() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;

    let mut engine = Engine::new(cfg);
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let telemetry = engine.telemetry();
    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let env = make_limit_envelope(
        "cid-late-fee",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    engine.tick().unwrap();

    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-late-fee".into()),
            client_order_id: Some("cid-late-fee".into()),
            account_id: Some(AccountId("acct-late-fee".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-late-fee".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-late-fee-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();

    // Mature all 6 horizons BEFORE FeeCharged arrives.
    for (seq, offset, bid, ask) in [
        (2_u64, 1_000_000_u64, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.35", "100.45"),
        (5, 8_000_000, "99.75", "99.85"),
        (6, 16_000_000, "100.45", "100.55"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    let gross = FillMarkoutSnapshot {
        h0s: "0".to_string(),
        h1s: "10".to_string(),
        h2s: "20".to_string(),
        h4s: "40".to_string(),
        h8s: "-20".to_string(),
        h16s: "50".to_string(),
        sample_count: 1,
    };
    assert_eq!(engine.fill_markout_snapshot(), Some(gross.clone()));
    assert_eq!(telemetry.fill_markouts.snapshot(), Some(gross));
    assert_eq!(engine.markout_tracker.matured_fee_records_len(), 1);

    // Late FeeCharged arrives at t0 + 20s (after 16s maturation): 0.055 quote = 5.5 bps.
    worker_queues
        .send_event(ExecutionEvent::FeeCharged {
            order_id: OrderId("oid-late-fee".into()),
            amount: dec("0.055"),
            timestamp: t0 + 20_000_000,
            fill_id: "fill-late-fee-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();

    let net_after_fee = FillMarkoutSnapshot {
        h0s: "-5.5".to_string(),
        h1s: "4.5".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 1,
    };
    assert_eq!(engine.fill_markout_snapshot(), Some(net_after_fee.clone()));
    assert_eq!(
        telemetry.fill_markouts.snapshot(),
        Some(net_after_fee.clone())
    );
    assert_eq!(engine.drain_fill_markout_window(), Some(net_after_fee));

    // A further late fee adjustment after window drain updates cumulative/telemetry
    // without corrupting the freshly emptied next rolling window.
    let (matched, adjusted) = engine.markout_tracker.on_fee_charged_detailed(
        &OrderId("oid-late-fee".into()),
        "fill-late-fee-1",
        dec("0.01"),
    );
    assert!(matched && adjusted);
    assert_eq!(engine.drain_fill_markout_window(), None);
    let updated = engine.fill_markout_snapshot().expect("cumulative adjusted");
    assert_eq!(updated.h0s, "-6.5");
    assert_eq!(updated.h16s, "43.5");
}

#[test]
fn silent_symbol_expires_past_60s_in_engine_tick_without_strategy_clock() {
    let t0 = 10_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;

    let mut engine = Engine::new(cfg);
    assert!(engine.strategy_clock_quantum_us.is_none());
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let telemetry = engine.telemetry();
    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let env = make_limit_envelope(
        "cid-silent",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-silent".into()),
            client_order_id: Some("cid-silent".into()),
            account_id: Some(AccountId("acct-silent".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-silent".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-silent-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);
    assert_eq!(engine.markout_dropped_stale_count(), 0);

    // Other symbol (ETHUSDT) ticks at t0 + 5s -> BTCUSDT still within 60s grace window.
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "ETHUSDT",
            VenueId::BYBIT,
            t0 + 5_000_000,
            1,
            &[("2999.5", "10")],
            &[("3000.5", "10")],
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);
    assert_eq!(engine.markout_dropped_stale_count(), 0);

    // ETHUSDT ticks at t0 + 70s (> 60s) -> silent BTCUSDT fill expires cleanly.
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "ETHUSDT",
            VenueId::BYBIT,
            t0 + 70_000_000,
            2,
            &[("3000.0", "10")],
            &[("3001.0", "10")],
        ))
        .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 0);
    assert_eq!(engine.markout_dropped_stale_count(), 1);
    assert_eq!(telemetry.fill_markouts.dropped_stale_count(), 1);
    assert_eq!(engine.fill_markout_snapshot(), None);
}

#[test]
fn wall_clock_strategy_clock_does_not_corrupt_exchange_timestamped_fills() {
    // Historical exchange timestamp years before local wall-clock now_micros().
    let t0 = 1_700_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;

    let mut engine = Engine::new(cfg);
    engine.register_strategy(ClockedNoopStrategy { interval_us: 1_000 });
    assert_eq!(engine.strategy_clock_quantum_us, Some(1_000));
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let env = make_limit_envelope(
        "cid-clock-domain",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-clock-domain".into()),
            client_order_id: Some("cid-clock-domain".into()),
            account_id: Some(AccountId("acct-clock-domain".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-clock-domain".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-clock-domain-1".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();

    // Run idle ticks with wall-clock PendingStrategyInput::Clock(now_micros()) far ahead of t0.
    std::thread::sleep(std::time::Duration::from_millis(2));
    engine.tick().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    engine.tick().unwrap();

    // Wall-clock ticks must NOT prematurely sample or expire the exchange-timestamped fill!
    assert_eq!(engine.pending_fill_markout_count(), 1);
    assert_eq!(engine.markout_dropped_stale_count(), 0);
    assert_eq!(engine.fill_markout_snapshot(), None);

    // Real event-time snapshots mature the fill with exact expected markouts.
    for (seq, offset, bid, ask) in [
        (2_u64, 1_000_000_u64, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.35", "100.45"),
        (5, 8_000_000, "99.75", "99.85"),
        (6, 16_000_000, "100.45", "100.55"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    assert_eq!(
        engine.fill_markout_snapshot(),
        Some(FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "40".to_string(),
            h8s: "-20".to_string(),
            h16s: "50".to_string(),
            sample_count: 1,
        })
    );
}

#[test]
fn disconnect_tombstone_blocks_late_fill_across_gap_in_tick_and_replay() {
    let t0 = 1_765_000_000_000_000_u64;
    let t1 = t0 + 1_000_000;
    let t2 = t0 + 2_000_000;
    let t3 = t0 + 3_000_000;

    // Modes 1..3 in Engine::tick: direct WS Disconnect, sequence-gapped Update, crossed Quote.
    for (mode, fault_event) in [
        (
            "ws_disconnect",
            MarketEvent::Disconnect {
                reason: "ws closed".to_string(),
                source_venue: Some(VenueId::BYBIT),
                symbol: None,
                connection_started_at: None,
            },
        ),
        (
            "seq_gapped_update",
            MarketEvent::Update(ports::BookUpdate {
                symbol: sym("BTCUSDT"),
                timestamp: t1,
                bids: vec![BookLevel::new_unchecked(100.05, 10.0)],
                asks: vec![BookLevel::new_unchecked(100.15, 10.0)],
                sequence: 99, // gaps past seq 1 -> AggregationEngine translates to Disconnect
                first_sequence: Some(90),
                is_snapshot: false,
                source_venue: Some(VenueId::BYBIT),
                timestamps: Default::default(),
                is_synthetic: false,
            }),
        ),
        (
            "crossed_quote",
            MarketEvent::Quote(ports::TopOfBook {
                symbol: sym("BTCUSDT"),
                timestamp: t1,
                bid: BookLevel::new_unchecked(101.0, 10.0),
                ask: BookLevel::new_unchecked(100.0, 10.0),
                sequence: 2,
                source_venue: Some(VenueId::BYBIT),
                timestamps: Default::default(),
            }),
        ),
    ] {
        let mut cfg = EngineConfig::default();
        cfg.ingestion.stale_threshold_us = u64::MAX;
        cfg.feed_validity.stale_age_us = u64::MAX;
        cfg.feed_validity.silence_limit_us = u64::MAX;
        let mut engine = Engine::new(cfg);
        engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
        let ingester = engine.create_event_ingester_pair();
        let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(eq);

        let env = make_limit_envelope(
            "cid-disc-gap",
            VenueId::BYBIT,
            "BTCUSDT",
            Side::Buy,
            "100.0",
            "1.0",
            TimeInForce::PostOnly,
        );
        engine
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: env,
                timestamp_us: t0,
            })
            .unwrap();

        // t0 valid snapshot -> t1 disconnect/gap/crossed -> t3 recovery snapshot.
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            ))
            .unwrap();
        engine.tick().unwrap();

        ingester.lock().unwrap().ingest(fault_event).unwrap();
        engine.tick().unwrap();

        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t3,
                100,
                &[("100.25", "10")],
                &[("100.35", "10")],
            ))
            .unwrap();
        engine.tick().unwrap();

        // Late Fill(t2) arriving after t3 recovery must hit the disconnect tombstone and fail closed.
        wq.send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-disc-gap".into()),
            client_order_id: Some("cid-disc-gap".into()),
            account_id: Some(AccountId("acct-disc".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t2,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
        wq.send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-disc-gap".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t2,
            fill_id: format!("fill-disc-{mode}"),
        })
        .unwrap();
        engine.tick().unwrap();

        assert_eq!(
            engine.pending_fill_markout_count(),
            0,
            "mode {mode}: late Fill(t2) across disconnect gap must not match pre-fault t0"
        );
        assert_eq!(
            engine.markout_unmeasurable_h0_count(),
            1,
            "mode {mode}: must count fail-closed rejection"
        );
    }

    // Mode 4: Deterministic replay step_wire_packet_deterministic tombstones Disconnect at t1.
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    let mut replay_engine = Engine::new_deterministic(cfg, t0);
    replay_engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let env = make_limit_envelope(
        "cid-replay-disc",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    replay_engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();
    replay_engine
        .step_wire_packet_deterministic(
            t0,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            )],
            |_| Vec::new(),
        )
        .unwrap();
    replay_engine
        .step_wire_packet_deterministic(
            t1,
            vec![MarketEvent::Disconnect {
                reason: "replay ws drop".to_string(),
                source_venue: Some(VenueId::BYBIT),
                symbol: None,
                connection_started_at: None,
            }],
            |_| Vec::new(),
        )
        .unwrap();
    replay_engine
        .step_wire_packet_deterministic(
            t3,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t3,
                2,
                &[("100.25", "10")],
                &[("100.35", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-replay-disc".into()),
                        client_order_id: Some("cid-replay-disc".into()),
                        account_id: Some(AccountId("acct-disc".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("1.0")),
                        requested_price: Some(Price(dec("100.0"))),
                        arrival_price: None,
                        timestamp: t2,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::Fill {
                        order_id: OrderId("oid-replay-disc".into()),
                        price: Price(dec("100.0")),
                        quantity: Quantity(dec("1.0")),
                        timestamp: t2,
                        fill_id: "fill-replay-disc".to_string(),
                    },
                ]
            },
        )
        .unwrap();
    assert_eq!(replay_engine.pending_fill_markout_count(), 0);
    assert_eq!(replay_engine.markout_unmeasurable_h0_count(), 1);
}

#[test]
fn late_fill_backfills_due_horizons_from_history_in_tick_and_replay() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    // Part 1: Engine::tick — snapshots at t0, t0+1s, t0+2s, t0+3s; late Fill(t0) arrives at t0+3s.
    let mut engine = Engine::new(cfg.clone());
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(eq);

    let env = make_limit_envelope(
        "cid-late-bf",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    for (seq, offset, bid, ask) in [
        (1_u64, 0_u64, "99.95", "100.05"),
        (2, 1_000_000, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    // At t0+3s (+30 bps), late Fill(t0) arrives — h1 MUST backfill +10 bps and h2 +20 bps (NOT +30 bps!).
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 3_000_000,
            4,
            &[("100.25", "10")],
            &[("100.35", "10")],
        ))
        .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-late-bf".into()),
        client_order_id: Some("cid-late-bf".into()),
        account_id: Some(AccountId("acct-bf".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1.0")),
        requested_price: Some(Price(dec("100.0"))),
        arrival_price: None,
        timestamp: t0,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    wq.send_event(ExecutionEvent::Fill {
        order_id: OrderId("oid-late-bf".into()),
        price: Price(dec("100.0")),
        quantity: Quantity(dec("1.0")),
        timestamp: t0,
        fill_id: "fill-late-bf".to_string(),
    })
    .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);

    for (seq, offset, bid, ask) in [
        (5_u64, 4_000_000_u64, "100.35", "100.45"),
        (6, 8_000_000, "100.75", "100.85"),
        (7, 16_000_000, "101.55", "101.65"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    assert_eq!(
        engine.fill_markout_snapshot(),
        Some(FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "40".to_string(),
            h8s: "80".to_string(),
            h16s: "160".to_string(),
            sample_count: 1,
        })
    );

    // Part 2: Deterministic replay — identical backfill [0, 10, 20, 40, 80, 160].
    let mut replay_engine = Engine::new_deterministic(cfg, t0);
    replay_engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let env2 = make_limit_envelope(
        "cid-replay-bf",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    replay_engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env2,
            timestamp_us: t0,
        })
        .unwrap();
    for (seq, offset, bid, ask) in [
        (1_u64, 0_u64, "99.95", "100.05"),
        (2, 1_000_000, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
    ] {
        replay_engine
            .step_wire_packet_deterministic(
                t0 + offset,
                vec![make_market_snapshot(
                    "BTCUSDT",
                    VenueId::BYBIT,
                    t0 + offset,
                    seq,
                    &[(bid, "10")],
                    &[(ask, "10")],
                )],
                |_| Vec::new(),
            )
            .unwrap();
    }
    replay_engine
        .step_wire_packet_deterministic(
            t0 + 3_000_000,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 3_000_000,
                4,
                &[("100.25", "10")],
                &[("100.35", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-replay-bf".into()),
                        client_order_id: Some("cid-replay-bf".into()),
                        account_id: Some(AccountId("acct-bf".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("1.0")),
                        requested_price: Some(Price(dec("100.0"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::Fill {
                        order_id: OrderId("oid-replay-bf".into()),
                        price: Price(dec("100.0")),
                        quantity: Quantity(dec("1.0")),
                        timestamp: t0,
                        fill_id: "fill-replay-bf".to_string(),
                    },
                ]
            },
        )
        .unwrap();
    for (seq, offset, bid, ask) in [
        (5_u64, 4_000_000_u64, "100.35", "100.45"),
        (6, 8_000_000, "100.75", "100.85"),
        (7, 16_000_000, "101.55", "101.65"),
    ] {
        replay_engine
            .step_wire_packet_deterministic(
                t0 + offset,
                vec![make_market_snapshot(
                    "BTCUSDT",
                    VenueId::BYBIT,
                    t0 + offset,
                    seq,
                    &[(bid, "10")],
                    &[(ask, "10")],
                )],
                |_| Vec::new(),
            )
            .unwrap();
    }
    assert_eq!(
        replay_engine.fill_markout_snapshot(),
        Some(FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "40".to_string(),
            h8s: "80".to_string(),
            h16s: "160".to_string(),
            sample_count: 1,
        })
    );
}

#[test]
fn late_fill_backfill_fails_closed_when_disconnect_tombstone_covers_due_horizon() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    let mut engine = Engine::new(cfg);
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(eq);

    let env = make_limit_envelope(
        "cid-bf-gap",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: t0,
        })
        .unwrap();

    // t0 valid -> t0+1s disconnect tombstone -> t0+3s recovery snapshot + late Fill(t0).
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    engine.tick().unwrap();

    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Disconnect {
            reason: "feed dropped before h1".to_string(),
            source_venue: Some(VenueId::BYBIT),
            symbol: None,
            connection_started_at: None,
        })
        .unwrap();
    engine.tick().unwrap();

    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 3_000_000,
            2,
            &[("100.25", "10")],
            &[("100.35", "10")],
        ))
        .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-bf-gap".into()),
        client_order_id: Some("cid-bf-gap".into()),
        account_id: Some(AccountId("acct-bf-gap".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1.0")),
        requested_price: Some(Price(dec("100.0"))),
        arrival_price: None,
        timestamp: t0,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    wq.send_event(ExecutionEvent::Fill {
        order_id: OrderId("oid-bf-gap".into()),
        price: Price(dec("100.0")),
        quantity: Quantity(dec("1.0")),
        timestamp: t0,
        fill_id: "fill-bf-gap".to_string(),
    })
    .unwrap();
    engine.tick().unwrap();

    assert_eq!(engine.pending_fill_markout_count(), 0);
    assert_eq!(engine.markout_unmeasurable_h0_count(), 1);
    assert_eq!(engine.fill_markout_snapshot(), None);
}

#[test]
fn phase1_exhausted_book_refreshes_after_phase2_own_order_cancel() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    let mut engine = Engine::new(cfg);
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(eq);

    // Order 1 fills at t0 (creating a pending markout awaiting h1..h16).
    let env1 = make_limit_envelope(
        "cid-exh-1",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env1,
            timestamp_us: t0,
        })
        .unwrap();
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0,
            1,
            &[("99.95", "10")],
            &[("100.05", "10")],
        ))
        .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-exh-1".into()),
        client_order_id: Some("cid-exh-1".into()),
        account_id: Some(AccountId("acct-exh".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1.0")),
        requested_price: Some(Price(dec("100.0"))),
        arrival_price: None,
        timestamp: t0,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    wq.send_event(ExecutionEvent::Fill {
        order_id: OrderId("oid-exh-1".into()),
        price: Price(dec("100.0")),
        quantity: Quantity(dec("1.0")),
        timestamp: t0,
        fill_id: "fill-exh-1".to_string(),
    })
    .unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.pending_fill_markout_count(), 1);

    // Submit Order 2 resting at 100.45 x 10 (matching the exact sole bid level at t0+16s!).
    let env2 = make_limit_envelope(
        "cid-exh-2",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.45",
        "10.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env2,
            timestamp_us: t0 + 1_000_000,
        })
        .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-exh-2".into()),
        client_order_id: Some("cid-exh-2".into()),
        account_id: Some(AccountId("acct-exh".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("10.0")),
        requested_price: Some(Price(dec("100.45"))),
        arrival_price: None,
        timestamp: t0 + 1_000_000,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    engine.tick().unwrap();

    // Advance t0+1s..t0+8s cleanly (bid=100.05..100.35 doesn't touch resting 100.45).
    for (seq, offset, bid, ask) in [
        (2_u64, 1_000_000_u64, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.25", "100.35"),
        (5, 8_000_000, "100.35", "100.45"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    // At t0+16s: Phase 1 book has ONLY bid 100.45 x 10 (100% exhausted by resting oid-exh-2 ->
    // Phase 1 captures sample.microprice == None!). Phase 2 cancels oid-exh-2 in the SAME tick.
    // Removing the `sample.microprice.is_some()` guard refreshes live_top16_microprice post-Phase-2
    // so Order 1 matures immediately on this tick with h16s = +50 bps!
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 16_000_000,
            6,
            &[("100.45", "10")],
            &[("100.55", "10")],
        ))
        .unwrap();
    wq.send_event(ExecutionEvent::OrderCanceled {
        order_id: OrderId("oid-exh-2".into()),
        timestamp: t0 + 16_000_000,
    })
    .unwrap();
    engine.tick().unwrap();

    assert_eq!(engine.pending_fill_markout_count(), 0);
    let snap = engine
        .fill_markout_snapshot()
        .expect("Phase 1 exhausted book must refresh post-Phase-2 cancel and mature fill");
    assert_eq!(snap.h16s, "50");
    assert_eq!(snap.sample_count, 1);
}

#[test]
fn p2_r2_late_fill_deferred_current_frame_unavailable_refreshes_in_phase3_while_historical_tombstone_fails_closed(
) {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    // Part 1: Late Fill(t0) arrives at t0+16s in the SAME tick where Phase 1's book was
    // exhausted solely by resting order oid-rest-1 (so Phase 1 recorded Unavailable at defer_ts_us
    // = t0+16s), and Phase 2 cancels oid-rest-1. Backfill must defer h16s to Phase 3 rather than
    // treating the current-frame Unavailable as a historical gap, maturing all 5 horizons cleanly!
    let mut engine = Engine::new(cfg.clone());
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(eq);

    let env_late = make_limit_envelope(
        "cid-late-defer-1",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_late,
            timestamp_us: t0,
        })
        .unwrap();
    let env_rest = make_limit_envelope(
        "cid-rest-defer-2",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.45",
        "10.0",
        TimeInForce::PostOnly,
    );
    engine
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_rest,
            timestamp_us: t0 + 500_000,
        })
        .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-rest-defer-2".into()),
        client_order_id: Some("cid-rest-defer-2".into()),
        account_id: Some(AccountId("acct-defer".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("10.0")),
        requested_price: Some(Price(dec("100.45"))),
        arrival_price: None,
        timestamp: t0 + 500_000,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();

    wq.send_event(ExecutionEvent::OrderAck {
        order_id: OrderId("oid-rest-defer-2".into()),
        timestamp: t0 + 500_000,
    })
    .unwrap();
    for (seq, offset, bid, ask) in [
        (1_u64, 0_u64, "99.95", "100.05"),
        (2, 1_000_000, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.25", "100.35"),
        (5, 8_000_000, "100.35", "100.45"),
    ] {
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine.tick().unwrap();
    }

    assert!(engine.account_ledger.has_resting_book_orders());
    // At t0+16s (defer_ts_us == due_ts for h16s):
    // Phase 1 sees bid 100.45 x 10 exhausted by oid-rest-defer-2 -> records Unavailable at t0+16s.
    // Phase 2 cancels oid-rest-defer-2 AND admits late Fill(t0).
    // Phase 3 refreshes t0+16s microprice -> 100.50 (+50 bps) and matures the fill!
    ingester
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 16_000_000,
            6,
            &[("100.45", "10")],
            &[("100.55", "10")],
        ))
        .unwrap();
    wq.send_event(ExecutionEvent::OrderCanceled {
        order_id: OrderId("oid-rest-defer-2".into()),
        timestamp: t0 + 16_000_000,
    })
    .unwrap();
    wq.send_event(ExecutionEvent::OrderNew {
        order_id: OrderId("oid-late-defer-1".into()),
        client_order_id: Some("cid-late-defer-1".into()),
        account_id: Some(AccountId("acct-defer".into())),
        symbol: sym("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1.0")),
        requested_price: Some(Price(dec("100.0"))),
        arrival_price: None,
        timestamp: t0,
        venue: Some(VenueId::BYBIT),
        strategy_id: "markout_test".to_string(),
    })
    .unwrap();
    wq.send_event(ExecutionEvent::Fill {
        order_id: OrderId("oid-late-defer-1".into()),
        price: Price(dec("100.0")),
        quantity: Quantity(dec("1.0")),
        timestamp: t0,
        fill_id: "fill-late-defer-1".to_string(),
    })
    .unwrap();
    engine.tick().unwrap();

    assert_eq!(engine.pending_fill_markout_count(), 0);
    assert_eq!(engine.markout_unmeasurable_h0_count(), 0);
    assert_eq!(
        engine.fill_markout_snapshot(),
        Some(FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "30".to_string(),
            h8s: "40".to_string(),
            h16s: "50".to_string(),
            sample_count: 1,
        })
    );

    // Part 2: A historical Disconnect tombstone strictly BEFORE defer_ts_us (at t0+7s < t0+16s)
    // spanning h8s MUST still fail closed even when Phase 2 frees the resting order at t0+16s.
    let mut engine_gap = Engine::new(cfg);
    engine_gap.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ing_gap = engine_gap.create_event_ingester_pair();
    let (eq_gap, mut wq_gap) = create_execution_queues(ExecutionQueueConfig::default());
    engine_gap.set_execution_queues(eq_gap);

    let env_gap = make_limit_envelope(
        "cid-late-hist-gap",
        VenueId::BYBIT,
        "BTCUSDT",
        Side::Buy,
        "100.0",
        "1.0",
        TimeInForce::PostOnly,
    );
    engine_gap
        .account_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env_gap,
            timestamp_us: t0,
        })
        .unwrap();
    for (seq, offset, bid, ask) in [
        (1_u64, 0_u64, "99.95", "100.05"),
        (2, 1_000_000, "100.05", "100.15"),
        (3, 2_000_000, "100.15", "100.25"),
        (4, 4_000_000, "100.25", "100.35"),
    ] {
        ing_gap
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + offset,
                seq,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        engine_gap.tick().unwrap();
    }
    // Historical disconnect strictly before defer_ts_us (covers h8s = t0+8s).
    ing_gap
        .lock()
        .unwrap()
        .ingest(MarketEvent::Disconnect {
            reason: "historical disconnect before h8s".to_string(),
            source_venue: Some(VenueId::BYBIT),
            symbol: None,
            connection_started_at: None,
        })
        .unwrap();
    engine_gap.tick().unwrap();

    ing_gap
        .lock()
        .unwrap()
        .ingest(make_market_snapshot(
            "BTCUSDT",
            VenueId::BYBIT,
            t0 + 16_000_000,
            5,
            &[("100.45", "10")],
            &[("100.55", "10")],
        ))
        .unwrap();
    wq_gap
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-late-hist-gap".into()),
            client_order_id: Some("cid-late-hist-gap".into()),
            account_id: Some(AccountId("acct-gap".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1.0")),
            requested_price: Some(Price(dec("100.0"))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".to_string(),
        })
        .unwrap();
    wq_gap
        .send_event(ExecutionEvent::Fill {
            order_id: OrderId("oid-late-hist-gap".into()),
            price: Price(dec("100.0")),
            quantity: Quantity(dec("1.0")),
            timestamp: t0,
            fill_id: "fill-late-hist-gap".to_string(),
        })
        .unwrap();
    engine_gap.tick().unwrap();

    assert_eq!(engine_gap.pending_fill_markout_count(), 0);
    assert_eq!(engine_gap.markout_unmeasurable_h0_count(), 1);
    assert_eq!(engine_gap.fill_markout_snapshot(), None);
}

#[test]
fn p2_r3_deterministic_replay_refreshes_book_history_after_phase_b_exec_reports_for_late_fills() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    // Part 1: Frame t0+1s has Phase A book exhausted by resting oid-replay-rest (while
    // markout_tracker is empty because Fill(t0) has not arrived yet!). Phase B cancels
    // oid-replay-rest. Post-Phase-B book_history refresh must overwrite t0+1s so late Fill(t0)
    // arriving at t0+3s backfills h1s = +10 bps cleanly instead of failing closed!
    let mut replay = Engine::new_deterministic(cfg.clone(), t0);
    replay.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));

    for (cid, px, qty, ts) in [
        ("cid-replay-late", "100.0", "1.0", t0),
        ("cid-replay-rest", "100.05", "10.0", t0),
    ] {
        let env = make_limit_envelope(
            cid,
            VenueId::BYBIT,
            "BTCUSDT",
            Side::Buy,
            px,
            qty,
            TimeInForce::PostOnly,
        );
        replay
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: env,
                timestamp_us: ts,
            })
            .unwrap();
    }

    // Frame t0: valid snapshot (99.95/100.05 -> micro=100.00) + resting order acknowledged.
    replay
        .step_wire_packet_deterministic(
            t0,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-replay-rest".into()),
                        client_order_id: Some("cid-replay-rest".into()),
                        account_id: Some(AccountId("acct-replay-r3".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("10.0")),
                        requested_price: Some(Price(dec("100.05"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::OrderAck {
                        order_id: OrderId("oid-replay-rest".into()),
                        timestamp: t0,
                    },
                ]
            },
        )
        .unwrap();
    assert!(replay.account_ledger.has_resting_book_orders());

    // Frame t0+1s: Phase A sees bid 100.05 x 10 exhausted by oid-replay-rest -> Unavailable;
    // Phase B cancels oid-replay-rest. Post-Phase-B refresh must update book_history[t0+1s] -> 100.10!
    replay
        .step_wire_packet_deterministic(
            t0 + 1_000_000,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 1_000_000,
                2,
                &[("100.05", "10")],
                &[("100.15", "10")],
            )],
            |_| {
                vec![ExecutionEvent::OrderCanceled {
                    order_id: OrderId("oid-replay-rest".into()),
                    timestamp: t0 + 1_000_000,
                }]
            },
        )
        .unwrap();

    // Frame t0+2s: 100.15 / 100.25 (+20 bps).
    replay
        .step_wire_packet_deterministic(
            t0 + 2_000_000,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 2_000_000,
                3,
                &[("100.15", "10")],
                &[("100.25", "10")],
            )],
            |_| Vec::new(),
        )
        .unwrap();

    // Frame t0+3s: late Fill(t0) arrives in Phase B -> must backfill h1s (+10 bps) & h2s (+20 bps)!
    replay
        .step_wire_packet_deterministic(
            t0 + 3_000_000,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 3_000_000,
                4,
                &[("100.25", "10")],
                &[("100.35", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-replay-late".into()),
                        client_order_id: Some("cid-replay-late".into()),
                        account_id: Some(AccountId("acct-replay-r3".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("1.0")),
                        requested_price: Some(Price(dec("100.0"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::Fill {
                        order_id: OrderId("oid-replay-late".into()),
                        price: Price(dec("100.0")),
                        quantity: Quantity(dec("1.0")),
                        timestamp: t0,
                        fill_id: "fill-replay-late-r3".to_string(),
                    },
                ]
            },
        )
        .unwrap();
    assert_eq!(replay.pending_fill_markout_count(), 1);
    assert_eq!(replay.markout_unmeasurable_h0_count(), 0);

    for (seq, offset, bid, ask) in [
        (5_u64, 4_000_000_u64, "100.35", "100.45"),
        (6, 8_000_000, "100.75", "100.85"),
        (7, 16_000_000, "101.55", "101.65"),
    ] {
        replay
            .step_wire_packet_deterministic(
                t0 + offset,
                vec![make_market_snapshot(
                    "BTCUSDT",
                    VenueId::BYBIT,
                    t0 + offset,
                    seq,
                    &[(bid, "10")],
                    &[(ask, "10")],
                )],
                |_| Vec::new(),
            )
            .unwrap();
    }
    assert_eq!(
        replay.fill_markout_snapshot(),
        Some(FillMarkoutSnapshot {
            h0s: "0".to_string(),
            h1s: "10".to_string(),
            h2s: "20".to_string(),
            h4s: "40".to_string(),
            h8s: "80".to_string(),
            h16s: "160".to_string(),
            sample_count: 1,
        })
    );

    // Part 2: A real Disconnect tombstone at t0+1s MUST stay intact even if Phase B applies
    // OrderCanceled in the same frame, so late Fill(t0) at t0+3s still fails closed!
    let mut replay_disc = Engine::new_deterministic(cfg, t0);
    replay_disc.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    for (cid, px, qty) in [
        ("cid-rd-late", "100.0", "1.0"),
        ("cid-rd-rest", "100.05", "10.0"),
    ] {
        replay_disc
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: make_limit_envelope(
                    cid,
                    VenueId::BYBIT,
                    "BTCUSDT",
                    Side::Buy,
                    px,
                    qty,
                    TimeInForce::PostOnly,
                ),
                timestamp_us: t0,
            })
            .unwrap();
    }
    replay_disc
        .step_wire_packet_deterministic(
            t0,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0,
                1,
                &[("99.95", "10")],
                &[("100.05", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-rd-rest".into()),
                        client_order_id: Some("cid-rd-rest".into()),
                        account_id: Some(AccountId("acct-rd".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("10.0")),
                        requested_price: Some(Price(dec("100.05"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::OrderAck {
                        order_id: OrderId("oid-rd-rest".into()),
                        timestamp: t0,
                    },
                ]
            },
        )
        .unwrap();
    assert!(replay_disc.account_ledger.has_resting_book_orders());
    replay_disc
        .step_wire_packet_deterministic(
            t0 + 1_000_000,
            vec![MarketEvent::Disconnect {
                reason: "ws dropped at t0+1s".to_string(),
                source_venue: Some(VenueId::BYBIT),
                symbol: None,
                connection_started_at: None,
            }],
            |_| {
                vec![ExecutionEvent::OrderCanceled {
                    order_id: OrderId("oid-rd-rest".into()),
                    timestamp: t0 + 1_000_000,
                }]
            },
        )
        .unwrap();
    replay_disc
        .step_wire_packet_deterministic(
            t0 + 3_000_000,
            vec![make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                t0 + 3_000_000,
                2,
                &[("100.25", "10")],
                &[("100.35", "10")],
            )],
            |_| {
                vec![
                    ExecutionEvent::OrderNew {
                        order_id: OrderId("oid-rd-late".into()),
                        client_order_id: Some("cid-rd-late".into()),
                        account_id: Some(AccountId("acct-rd".into())),
                        symbol: sym("BTCUSDT"),
                        side: Side::Buy,
                        quantity: Quantity(dec("1.0")),
                        requested_price: Some(Price(dec("100.0"))),
                        arrival_price: None,
                        timestamp: t0,
                        venue: Some(VenueId::BYBIT),
                        strategy_id: "markout_test".to_string(),
                    },
                    ExecutionEvent::Fill {
                        order_id: OrderId("oid-rd-late".into()),
                        price: Price(dec("100.0")),
                        quantity: Quantity(dec("1.0")),
                        timestamp: t0,
                        fill_id: "fill-rd-late".to_string(),
                    },
                ]
            },
        )
        .unwrap();
    assert_eq!(replay_disc.pending_fill_markout_count(), 0);
    assert_eq!(replay_disc.markout_unmeasurable_h0_count(), 1);
    assert_eq!(replay_disc.fill_markout_snapshot(), None);
}

#[test]
fn p2_r4_live_cancel_refreshes_empty_tracker_history_for_late_fill() {
    let t0 = 1_765_000_000_000_000_u64;
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;
    let mut engine = Engine::new(cfg);
    engine.set_account_ledger(AccountLedger::with_cash_balance(dec("100000")));
    let ingester = engine.create_event_ingester_pair();
    let (eq, mut wq) = create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(eq);
    let mut orders = Vec::new();
    for (cid, px, qty) in [("rest", "100.05", "10"), ("late", "100", "1")] {
        engine
            .account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: make_limit_envelope(
                    cid,
                    VenueId::BYBIT,
                    "BTCUSDT",
                    Side::Buy,
                    px,
                    qty,
                    TimeInForce::PostOnly,
                ),
                timestamp_us: t0,
            })
            .unwrap();
        orders.push(ExecutionEvent::OrderNew {
            order_id: OrderId(cid.into()),
            client_order_id: Some(cid.into()),
            account_id: Some(AccountId("acct-r4".into())),
            symbol: sym("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec(qty)),
            requested_price: Some(Price(dec(px))),
            arrival_price: None,
            timestamp: t0,
            venue: Some(VenueId::BYBIT),
            strategy_id: "markout_test".into(),
        });
    }
    let mut orders = orders.into_iter();
    for (seq, (second, bid, ask)) in [
        (0, "99.95", "100.05"),
        (1, "100.05", "100.15"),
        (2, "100.15", "100.25"),
        (3, "100.25", "100.35"),
        (4, "100.35", "100.45"),
        (8, "100.75", "100.85"),
        (16, "101.55", "101.65"),
    ]
    .into_iter()
    .enumerate()
    {
        let ts = t0 + second * 1_000_000;
        ingester
            .lock()
            .unwrap()
            .ingest(make_market_snapshot(
                "BTCUSDT",
                VenueId::BYBIT,
                ts,
                seq as u64 + 1,
                &[(bid, "10")],
                &[(ask, "10")],
            ))
            .unwrap();
        match second {
            0 => {
                wq.send_event(orders.next().unwrap()).unwrap();
                wq.send_event(ExecutionEvent::OrderAck {
                    order_id: OrderId("rest".into()),
                    timestamp: t0,
                })
                .unwrap();
            }
            1 => {
                assert!(engine.account_ledger.has_resting_book_orders());
                assert_eq!(engine.pending_fill_markout_count(), 0);
                wq.send_event(ExecutionEvent::OrderCanceled {
                    order_id: OrderId("rest".into()),
                    timestamp: ts,
                })
                .unwrap();
            }
            3 => {
                wq.send_event(orders.next().unwrap()).unwrap();
                wq.send_event(ExecutionEvent::Fill {
                    order_id: OrderId("late".into()),
                    price: Price(dec("100")),
                    quantity: Quantity(dec("1")),
                    timestamp: t0,
                    fill_id: "r4-late".into(),
                })
                .unwrap();
            }
            _ => {}
        }
        engine.tick().unwrap();
        if second == 3 {
            assert_eq!(engine.pending_fill_markout_count(), 1);
            assert_eq!(engine.markout_unmeasurable_h0_count(), 0);
        }
    }
    let snapshot = engine.fill_markout_snapshot().unwrap();
    assert_eq!(snapshot.sample_count, 1);
    assert_eq!(snapshot.h1s, "10");
    assert_eq!(engine.markout_unmeasurable_h0_count(), 0);
}
