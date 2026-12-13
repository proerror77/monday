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
