//! Comprehensive clean-room physics unit tests for [`super::L2OrderQueueState`],
//! [`super::RecentJoinsRing`], and [`super::super::types::L2QueueConfig`].

#![forbid(unsafe_code)]

use std::str::FromStr;
use std::sync::atomic::Ordering;

use hft_core::{Price, Quantity, Side};
use rust_decimal::Decimal;

use super::super::types::{L2QueueConfig, L2QueueTelemetryAtomic, TradeThroughFillModel};
use super::{
    compute_nonlinear_cancel_ahead, L2BookObservation, L2OrderContext, L2OrderQueueState,
    QueueVisibility, RecentJoinsRing,
};

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn obs(
    best_bid: (Decimal, Decimal),
    best_ask: (Decimal, Decimal),
    deepest: Decimal,
    level_qty: Decimal,
    top10_usd: Decimal,
) -> L2BookObservation {
    L2BookObservation {
        best_bid: Some((Price(best_bid.0), Quantity(best_bid.1))),
        best_ask: Some((Price(best_ask.0), Quantity(best_ask.1))),
        deepest_same_side_price: Some(Price(deepest)),
        same_side_level_qty: Quantity(level_qty),
        same_side_top10_usd: top10_usd,
        is_synthetic: false,
        is_crossed: best_bid.0 >= best_ask.0,
    }
}

#[test]
fn l2_queue_config_defaults_serde_and_fail_closed_validation() {
    let cfg = L2QueueConfig::default();
    assert_eq!(cfg.cancel_exponent, 2.0);
    assert_eq!(cfg.joins_behind_slots, 8);
    assert_eq!(cfg.joins_behind_rel_tol, 0.01);
    assert_eq!(cfg.book_lead_us, 0);
    assert_eq!(cfg.trade_shown_window_ms, 1_000);
    assert_eq!(cfg.out_of_view_fallback_top10_frac, 0.5);
    assert_eq!(cfg.out_of_view_fallback_min_usd, 2_000.0);
    assert_eq!(cfg.out_of_view_fallback_max_usd, 50_000.0);
    assert!(cfg.enable_passive_book_cross);
    assert_eq!(cfg.min_partial_notional_usd, Decimal::from(5));
    assert!(cfg.validate().is_ok());

    // Serde YAML empty opt-in uses Q-1 P0-0 defaults.
    let parsed: TradeThroughFillModel =
        serde_yaml::from_str("kind: l2_queue\n").expect("parse l2_queue defaults");
    assert_eq!(parsed, TradeThroughFillModel::l2_queue_default());

    let custom: TradeThroughFillModel =
        serde_yaml::from_str("kind: l2_queue\ncancel_exponent: 2.5\nbook_lead_us: 50000\n")
            .expect("parse custom l2_queue");
    let custom_cfg = custom.l2_queue_config().expect("l2_queue variant");
    assert_eq!(custom_cfg.cancel_exponent, 2.5);
    assert_eq!(custom_cfg.book_lead_us, 50_000);
    assert_eq!(custom_cfg.joins_behind_slots, 8);

    // Fail-closed validation checks.
    for bad in [
        L2QueueConfig {
            cancel_exponent: 0.99,
            ..Default::default()
        },
        L2QueueConfig {
            cancel_exponent: f64::NAN,
            ..Default::default()
        },
        L2QueueConfig {
            cancel_exponent: f64::INFINITY,
            ..Default::default()
        },
        L2QueueConfig {
            joins_behind_rel_tol: -0.01,
            ..Default::default()
        },
        L2QueueConfig {
            joins_behind_rel_tol: 1.01,
            ..Default::default()
        },
        L2QueueConfig {
            out_of_view_fallback_top10_frac: 0.0,
            ..Default::default()
        },
        L2QueueConfig {
            out_of_view_fallback_min_usd: 0.0,
            ..Default::default()
        },
        L2QueueConfig {
            out_of_view_fallback_min_usd: 60_000.0,
            out_of_view_fallback_max_usd: 50_000.0,
            ..Default::default()
        },
        L2QueueConfig {
            min_partial_notional_usd: Decimal::from(-1),
            ..Default::default()
        },
    ] {
        assert!(bad.validate().is_err(), "expected invalid config: {bad:?}");
    }
}

#[test]
fn nonlinear_cancel_ahead_exponent_2_vs_1_and_physical_clamping() {
    // ahead=50, prev=100 (share=0.5), net_cancel=20, behind=50:
    // k=1.0 -> 20 * 0.5 = 10; k=2.0 -> 20 * 0.25 = 5 (strictly less optimistic!).
    let d_lin = compute_nonlinear_cancel_ahead(dec("50"), dec("100"), dec("20"), 1.0);
    let d_sq = compute_nonlinear_cancel_ahead(dec("50"), dec("100"), dec("20"), 2.0);
    assert_eq!(d_lin, dec("10"));
    assert_eq!(d_sq, dec("5"));
    assert!(d_sq < d_lin);

    // Physical lower bound: net_cancel=70 > behind=50 -> min_cancel = 20!
    // Raw (50/100)^2 * 70 = 17.5 < 20 -> clamped up to 20 so ahead <= new_qty (30).
    let d_clamped_low = compute_nonlinear_cancel_ahead(dec("50"), dec("100"), dec("70"), 2.0);
    assert_eq!(d_clamped_low, dec("20"));

    // Verify full book-update invariant ahead <= new_level_qty.
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("50")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("50"),
        dec("10000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    // Join +50 behind -> last_level=100, ahead=50.
    let book1 = obs(
        (dec("100"), dec("100")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("100"),
        dec("10000"),
    );
    let ctx1 = L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("5"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: 1_000,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    state.on_book_update(&book1, Decimal::ZERO, &ctx1);

    // Drop 100 -> 30 (drop=70, does not match join 50): deducted=20 -> ahead=30 == new_qty!
    let book2 = obs(
        (dec("100"), dec("30")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("30"),
        dec("10000"),
    );
    let ctx2 = L2OrderContext {
        event_ts_us: 2_000,
        ..ctx1
    };
    state.on_book_update(&book2, Decimal::ZERO, &ctx2);
    match state.visibility() {
        QueueVisibility::InView {
            ahead_qty,
            last_level_qty,
            ..
        } => {
            assert_eq!(*ahead_qty, dec("30"));
            assert_eq!(*last_level_qty, dec("30"));
            assert!(*ahead_qty <= *last_level_qty);
        }
        other => panic!("expected InView, got {other:?}"),
    }
}

#[test]
fn recent_joins_ring_flicker_guard_tolerance_and_eviction() {
    let mut ring = RecentJoinsRing::new(8);
    // Fill 8 slots (10..80), then push 90 -> evicts oldest (10).
    for i in 1..=9 {
        ring.push(Decimal::from(i * 10));
    }
    assert_eq!(ring.len(), 8);
    assert!(!ring.try_match_and_remove(dec("10"), 0.01)); // evicted
    assert!(ring.try_match_and_remove(dec("20.2"), 0.01)); // 1% boundary match on 20
    assert!(!ring.try_match_and_remove(dec("20"), 0.01)); // already consumed!
    assert!(!ring.try_match_and_remove(dec("30.31"), 0.01)); // > 1% tol on 30

    // End-to-end flicker cancel vs genuine cancel in L2OrderQueueState.
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("100")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("100"),
        dec("20000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );

    let mk_ctx = |ts| L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("5"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    // Join +20 behind -> level=120, ahead=100.
    let book_join = obs(
        (dec("100"), dec("120")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("120"),
        dec("20000"),
    );
    state.on_book_update(&book_join, Decimal::ZERO, &mk_ctx(1_000));

    // Flicker cancel -20.1 (within 1% of 20.0 -> 0.5% diff): deducts 0 from ahead!
    let book_flicker = obs(
        (dec("100"), dec("99.9")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("99.9"),
        dec("20000"),
    );
    state.on_book_update(&book_flicker, Decimal::ZERO, &mk_ctx(2_000));
    assert_eq!(
        telemetry
            .l2_flicker_cancels_filtered_count
            .load(Ordering::Relaxed),
        1
    );
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => {
            // Deducted 0, clamped strictly <= new_qty (99.9).
            assert_eq!(*ahead_qty, dec("99.9"));
        }
        other => panic!("expected InView, got {other:?}"),
    }

    // Second join +50 behind -> level=149.9, ahead=99.9.
    let book_join2 = obs(
        (dec("100"), dec("149.9")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("149.9"),
        dec("20000"),
    );
    state.on_book_update(&book_join2, Decimal::ZERO, &mk_ctx(3_000));
    // Non-matching cancel -25 (> 1% off from 50): deducts via (99.9/149.9)^2 * 25 > 0!
    let book_non_match = obs(
        (dec("100"), dec("124.9")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("124.9"),
        dec("20000"),
    );
    state.on_book_update(&book_non_match, Decimal::ZERO, &mk_ctx(4_000));
    assert_eq!(
        telemetry
            .l2_flicker_cancels_filtered_count
            .load(Ordering::Relaxed),
        1
    );
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => {
            assert!(
                *ahead_qty < dec("99.9"),
                "non-matching cancel must deduct ahead"
            );
            assert!(
                *ahead_qty > dec("80"),
                "nonlinear (ahead/prev)^2 must be conservative"
            );
        }
        other => panic!("expected InView, got {other:?}"),
    }
}

#[test]
fn out_of_view_never_zero_anchors_on_entry_and_usd_clamped_fallback_on_sweep() {
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    // Book observed down to 99.00; our deep -200 bps bid is at 98.00 -> OutOfView!
    let shallow_book = obs(
        (dec("100"), dec("10")),
        (dec("100.1"), dec("10")),
        dec("99"),
        Decimal::ZERO,
        dec("20000"),
    );
    let mut order_enter = L2OrderQueueState::new_at_activation(
        Some(&shallow_book),
        Side::Buy,
        Price(dec("98")),
        &cfg,
        &telemetry,
    );
    assert_eq!(*order_enter.visibility(), QueueVisibility::OutOfView);

    // Later L2 snapshot brings 98.00 into view with displayed qty=42.5 -> anchors to 42.5!
    let deeper_book = obs(
        (dec("98.5"), dec("10")),
        (dec("98.6"), dec("10")),
        dec("97.5"),
        dec("42.5"),
        dec("20000"),
    );
    let ctx = L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("98")),
        remaining_qty: dec("1"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: 10_000,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    order_enter.on_book_update(&deeper_book, Decimal::ZERO, &ctx);
    match order_enter.visibility() {
        QueueVisibility::InView {
            ahead_qty,
            last_level_qty,
            ..
        } => {
            assert_eq!(*ahead_qty, dec("42.5"));
            assert_eq!(*last_level_qty, dec("42.5"));
        }
        other => panic!("expected InView after entering depth, got {other:?}"),
    }

    // Test 3 fallback USD clamp regimes on sudden trade at limit_px=100 while OutOfView:
    // (a) Low top10_usd=$1,000 -> 0.5*1000=$500 clamped to floor $2,000 -> 20 qty ahead!
    let mut o_low =
        L2OrderQueueState::new_at_activation(None, Side::Buy, Price(dec("100")), &cfg, &telemetry);
    assert_eq!(*o_low.visibility(), QueueVisibility::OutOfView);
    let ctx_100 = L2OrderContext {
        limit_px: Price(dec("100")),
        ..ctx
    };
    let d_low = o_low.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("5")),
        dec("1000"),
        &ctx_100,
    );
    assert_eq!(d_low.fill_qty, Decimal::ZERO);
    match o_low.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("15")), // 20 - 5
        other => panic!("expected InView, got {other:?}"),
    }

    // (b) Mid top10_usd=$20,000 -> 0.5*20000=$10,000 -> 100 qty ahead!
    let mut o_mid =
        L2OrderQueueState::new_at_activation(None, Side::Buy, Price(dec("100")), &cfg, &telemetry);
    let d_mid = o_mid.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("10")),
        dec("20000"),
        &ctx_100,
    );
    assert_eq!(d_mid.fill_qty, Decimal::ZERO);
    match o_mid.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("90")), // 100 - 10
        other => panic!("expected InView, got {other:?}"),
    }

    // (c) Huge top10_usd=$500,000 -> 0.5*500k=$250k clamped to ceiling $50,000 -> 500 qty ahead!
    let mut o_hi =
        L2OrderQueueState::new_at_activation(None, Side::Buy, Price(dec("100")), &cfg, &telemetry);
    let d_hi = o_hi.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("20")),
        dec("500000"),
        &ctx_100,
    );
    assert_eq!(d_hi.fill_qty, Decimal::ZERO);
    match o_hi.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("480")), // 500 - 20
        other => panic!("expected InView, got {other:?}"),
    }
    assert_eq!(
        telemetry
            .l2_out_of_view_fallback_anchors_count
            .load(Ordering::Relaxed),
        3
    );
}

#[test]
fn trades_first_dedup_prevents_double_deduction_within_window_and_expires_after() {
    let cfg = L2QueueConfig::default(); // trade_shown_window_ms = 1_000 (1_000_000 us)
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("100")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("100"),
        dec("20000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let mk_ctx = |ts| L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("5"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };

    // Trade of 20 at t=1_000_000 -> ahead 100 -> 80.
    state.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("20")),
        dec("20000"),
        &mk_ctx(1_000_000),
    );
    // L2 drop 100 -> 80 at t=1_500_000 (500ms <= 1000ms) -> deduped completely, ahead stays 80!
    let book1 = obs(
        (dec("100"), dec("80")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("80"),
        dec("20000"),
    );
    state.on_book_update(&book1, Decimal::ZERO, &mk_ctx(1_500_000));
    assert_eq!(
        telemetry
            .l2_trades_first_dedup_count
            .load(Ordering::Relaxed),
        1
    );
    match state.visibility() {
        QueueVisibility::InView {
            ahead_qty,
            last_level_qty,
            ..
        } => {
            assert_eq!(*ahead_qty, dec("80"));
            assert_eq!(*last_level_qty, dec("80"));
        }
        other => panic!("expected InView, got {other:?}"),
    }

    // Second trade of 10 at t=2_000_000 -> ahead 80 -> 70; L2 drop at t=3_000_001 (> 1000ms) expires!
    state.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("10")),
        dec("20000"),
        &mk_ctx(2_000_000),
    );
    let book2 = obs(
        (dec("100"), dec("70")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("70"),
        dec("20000"),
    );
    state.on_book_update(&book2, Decimal::ZERO, &mk_ctx(3_000_001));
    assert_eq!(
        telemetry
            .l2_trades_first_dedup_count
            .load(Ordering::Relaxed),
        1
    );
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => {
            // Expired trade not deduped -> genuine nonlinear cancel deduction from 70!
            assert!(*ahead_qty < dec("70"));
        }
        other => panic!("expected InView, got {other:?}"),
    }
}

#[test]
fn book_lead_dedup_undoes_prior_cancel_deduction_without_double_counting() {
    let cfg = L2QueueConfig {
        book_lead_us: 50_000, // 50ms
        ..Default::default()
    };
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("50")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("50"),
        dec("20000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let mk_ctx = |ts| L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("5"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };

    // Join +50 behind -> level=100, ahead=50.
    let book1 = obs(
        (dec("100"), dec("100")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("100"),
        dec("20000"),
    );
    state.on_book_update(&book1, Decimal::ZERO, &mk_ctx(5_000));

    // Leading book drop 100 -> 80 (drop=20) at t=10_000: (50/100)^2 * 20 = 5 deducted -> ahead=45.
    let book2 = obs(
        (dec("100"), dec("80")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("80"),
        dec("20000"),
    );
    state.on_book_update(&book2, Decimal::ZERO, &mk_ctx(10_000));
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("45")),
        other => panic!("expected InView, got {other:?}"),
    }

    // Trade of 20 arrives 15ms later (t=25_000 <= 50_000): undoes 5, consumes 20 -> ahead == 30 exact!
    let d = state.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("20")),
        dec("20000"),
        &mk_ctx(25_000),
    );
    assert_eq!(d.fill_qty, Decimal::ZERO);
    assert_eq!(
        telemetry.l2_book_lead_dedup_count.load(Ordering::Relaxed),
        1
    );
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("30")),
        other => panic!("expected InView, got {other:?}"),
    }
}

#[test]
fn passive_book_cross_strict_vs_exact_lock_and_synthetic_bypass_and_dirty_prints() {
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("50")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("50"),
        dec("20000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let mk_ctx = |ts| L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("5"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };

    // 1. Hard is_synthetic == true bypass: strict cross on synthetic book NEVER fills or mutates ahead!
    let mut synth = obs(
        (dec("98"), dec("10")),
        (dec("99"), dec("100")),
        dec("95"),
        Decimal::ZERO,
        dec("20000"),
    );
    synth.is_synthetic = true;
    let d_synth = state.on_book_update(&synth, Decimal::ZERO, &mk_ctx(1_000));
    assert_eq!(d_synth.fill_qty, Decimal::ZERO);
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("50")),
        other => panic!("expected InView untouched, got {other:?}"),
    }

    // 2. Dirty prints (price <= 0 or qty <= 0) are dropped fail-closed.
    assert_eq!(
        state
            .on_trade(
                Side::Sell,
                Price(Decimal::ZERO),
                Quantity(dec("100")),
                dec("20000"),
                &mk_ctx(1_500)
            )
            .fill_qty,
        Decimal::ZERO
    );
    assert_eq!(
        state
            .on_trade(
                Side::Sell,
                Price(dec("99")),
                Quantity(Decimal::ZERO),
                dec("20000"),
                &mk_ctx(1_600)
            )
            .fill_qty,
        Decimal::ZERO
    );
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("50")),
        other => panic!("expected InView untouched, got {other:?}"),
    }

    // 3. Exact lock (best_ask == 100, opp_qty=20) respects ahead_qty=50 -> consumes 20, ahead=30, zero fill!
    let lock_book = obs(
        (dec("99"), dec("10")),
        (dec("100"), dec("20")),
        dec("95"),
        Decimal::ZERO,
        dec("20000"),
    );
    let d_lock1 = state.on_book_update(&lock_book, Decimal::ZERO, &mk_ctx(2_000));
    assert_eq!(d_lock1.fill_qty, Decimal::ZERO);
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("30")),
        other => panic!("expected InView, got {other:?}"),
    }
    // Repeated identical lock snapshot does NOT double-subtract!
    let d_lock_repeat = state.on_book_update(&lock_book, Decimal::ZERO, &mk_ctx(2_500));
    assert_eq!(d_lock_repeat.fill_qty, Decimal::ZERO);
    match state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("30")),
        other => panic!("expected InView, got {other:?}"),
    }

    // 4. Strict opposite cross (best_ask = 99.9 < 100) fills full remaining_qty=5 without a trade!
    let cross_book = obs(
        (dec("99"), dec("10")),
        (dec("99.9"), dec("1")),
        dec("95"),
        Decimal::ZERO,
        dec("20000"),
    );
    let d_cross = state.on_book_update(&cross_book, Decimal::ZERO, &mk_ctx(3_000));
    assert_eq!(d_cross.fill_qty, dec("5"));
    assert!(d_cross.passive_book_cross);
}

#[test]
fn in_view_order_drifting_beyond_shallow_window_preserves_ahead_qty() {
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let book0 = obs(
        (dec("100"), dec("10")),
        (dec("101"), dec("10")),
        dec("98"),
        dec("60"),
        dec("20000"),
    );
    let mut state = L2OrderQueueState::new_at_activation(
        Some(&book0),
        Side::Buy,
        Price(dec("98")),
        &cfg,
        &telemetry,
    );
    // Market rallies so top-20 deepest bid moves up to 102 (98 is now outside observed window).
    let rallied = obs(
        (dec("105"), dec("10")),
        (dec("106"), dec("10")),
        dec("102"),
        Decimal::ZERO,
        dec("20000"),
    );
    let ctx = L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("98")),
        remaining_qty: dec("2"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: 10_000,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    state.on_book_update(&rallied, Decimal::ZERO, &ctx);
    match state.visibility() {
        QueueVisibility::InView {
            ahead_qty,
            last_level_qty,
            ..
        } => {
            assert_eq!(
                *ahead_qty,
                dec("60"),
                "drifting out of window must NEVER zero ahead_qty"
            );
            assert_eq!(*last_level_qty, dec("60"));
        }
        other => panic!("expected InView preserved, got {other:?}"),
    }
}

#[test]
fn p1_1_dust_print_never_fabricates_min_notional_fill_and_sub_min_accumulates_without_starvation() {
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let empty_level = obs(
        (dec("100"), Decimal::ZERO),
        (dec("101"), dec("10")),
        dec("95"),
        Decimal::ZERO,
        dec("20000"),
    );

    // Regression (a): $0.10 print (0.001 @ 100) on $5.00 order (0.05 @ 100, min_notional=$5)
    // must NOT snap-fabricate a $5.00 full fill!
    let mut state_small = L2OrderQueueState::new_at_activation(
        Some(&empty_level),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let ctx_small = L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("0.05"),
        qty_step: Some(dec("0.001")),
        min_notional_usd: Decimal::from(5),
        event_ts_us: 1_000,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    let d_tiny = state_small.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("0.001")),
        dec("20000"),
        &ctx_small,
    );
    assert_eq!(
        d_tiny.fill_qty,
        Decimal::ZERO,
        "$0.10 print must never fabricate a $5.00 fill"
    );
    assert_eq!(state_small.pending_fill_qty(), dec("0.001"));

    // 48 more $0.10 prints reach $4.90 -> still zero fill; 50th print reaches $5.00 -> fills 0.05!
    for i in 2..50_u64 {
        let d = state_small.on_trade(
            Side::Sell,
            Price(dec("100")),
            Quantity(dec("0.001")),
            dec("20000"),
            &L2OrderContext {
                event_ts_us: i * 1_000,
                ..ctx_small
            },
        );
        assert_eq!(d.fill_qty, Decimal::ZERO);
    }
    let d_50 = state_small.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("0.001")),
        dec("20000"),
        &L2OrderContext {
            event_ts_us: 50_000,
            ..ctx_small
        },
    );
    assert_eq!(d_50.fill_qty, dec("0.05"));
    assert_eq!(state_small.pending_fill_qty(), Decimal::ZERO);

    // Regression (b): 100 x $4 prints ($400 total) at ahead=0 on a 4.0 ($400) order
    // accumulate via pending_fill_qty and fill 4.0 cleanly without starvation.
    let mut state_acc = L2OrderQueueState::new_at_activation(
        Some(&empty_level),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let mut remaining = dec("4");
    let mut total_filled = Decimal::ZERO;
    let mut fill_events = 0_u32;
    for i in 1..=100_u64 {
        let ctx_acc = L2OrderContext {
            side: Side::Buy,
            limit_px: Price(dec("100")),
            remaining_qty: remaining,
            qty_step: Some(dec("0.01")),
            min_notional_usd: Decimal::from(5),
            event_ts_us: i * 1_000,
            cfg: &cfg,
            telemetry: &telemetry,
        };
        let d = state_acc.on_trade(
            Side::Sell,
            Price(dec("100")),
            Quantity(dec("0.04")),
            dec("20000"),
            &ctx_acc,
        );
        if d.fill_qty > Decimal::ZERO {
            assert!(
                d.fill_qty * dec("100") >= Decimal::from(5),
                "each partial fill must meet min_notional=$5"
            );
            remaining -= d.fill_qty;
            total_filled += d.fill_qty;
            fill_events += 1;
        }
    }
    assert_eq!(total_filled, dec("4"));
    assert_eq!(remaining, Decimal::ZERO);
    assert_eq!(fill_events, 50);
    assert_eq!(state_acc.pending_fill_qty(), Decimal::ZERO);

    // Sub-step remainder snapping still works ONLY when delta meets min_notional and
    // remaining_after < qty_step (0.05 < 0.1).
    let mut state_step = L2OrderQueueState::new_at_activation(
        Some(&empty_level),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let d_snap = state_step.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("1.0")),
        dec("20000"),
        &L2OrderContext {
            side: Side::Buy,
            limit_px: Price(dec("100")),
            remaining_qty: dec("1.05"),
            qty_step: Some(dec("0.1")),
            min_notional_usd: Decimal::from(5),
            event_ts_us: 1_000,
            cfg: &cfg,
            telemetry: &telemetry,
        },
    );
    assert_eq!(d_snap.fill_qty, dec("1.05"));
    assert_eq!(state_step.pending_fill_qty(), Decimal::ZERO);
}

#[test]
fn at_price_l2_trade_requires_opposite_aggressor_while_strict_trade_through_is_side_agnostic() {
    let cfg = L2QueueConfig::default();
    let telemetry = L2QueueTelemetryAtomic::default();
    let book_buy = obs(
        (dec("100"), dec("10")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("10"),
        dec("20000"),
    );
    let mut buy_state = L2OrderQueueState::new_at_activation(
        Some(&book_buy),
        Side::Buy,
        Price(dec("100")),
        &cfg,
        &telemetry,
    );
    let buy_ctx = |ts| L2OrderContext {
        side: Side::Buy,
        limit_px: Price(dec("100")),
        remaining_qty: dec("2"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };

    // Same-side Buy aggressor at 100 must NOT consume resting Buy@100 queue, fill, or record trade_shown.
    let d_same = buy_state.on_trade(
        Side::Buy,
        Price(dec("100")),
        Quantity(dec("15")),
        dec("20000"),
        &buy_ctx(1_000),
    );
    assert_eq!(d_same.fill_qty, Decimal::ZERO);
    assert!(!buy_state.touched_while_queued());
    match buy_state.visibility() {
        QueueVisibility::InView { ahead_qty, .. } => assert_eq!(*ahead_qty, dec("10")),
        other => panic!("expected InView untouched, got {other:?}"),
    }
    // Verify trade_shown was NOT polluted: a subsequent real book drop is NOT deduped!
    let book_drop = obs(
        (dec("100"), dec("8")),
        (dec("101"), dec("10")),
        dec("95"),
        dec("8"),
        dec("20000"),
    );
    buy_state.on_book_update(&book_drop, Decimal::ZERO, &buy_ctx(2_000));
    assert_eq!(
        telemetry
            .l2_trades_first_dedup_count
            .load(Ordering::Relaxed),
        0
    );

    // Opposite-side Sell aggressor at 100 DOES consume remaining ahead=8 and fills 1.
    let d_opp = buy_state.on_trade(
        Side::Sell,
        Price(dec("100")),
        Quantity(dec("9")),
        dec("20000"),
        &buy_ctx(3_000),
    );
    assert_eq!(d_opp.fill_qty, dec("1"));
    assert!(buy_state.touched_while_queued());

    // Strictly better trade-through (99.5 < 100) clears remaining resting Buy even if trade.side == Buy.
    let d_strict = buy_state.on_trade(
        Side::Buy,
        Price(dec("99.5")),
        Quantity(dec("0.1")),
        dec("20000"),
        &L2OrderContext {
            remaining_qty: dec("1"),
            ..buy_ctx(4_000)
        },
    );
    assert_eq!(d_strict.fill_qty, dec("1"));

    // Mirror check on resting Sell@101: Sell aggressor at 101 ignored; Buy aggressor consumes & fills.
    let book_sell = obs(
        (dec("100"), dec("10")),
        (dec("101"), dec("10")),
        dec("105"),
        dec("10"),
        dec("20000"),
    );
    let mut sell_state = L2OrderQueueState::new_at_activation(
        Some(&book_sell),
        Side::Sell,
        Price(dec("101")),
        &cfg,
        &telemetry,
    );
    let sell_ctx = |ts| L2OrderContext {
        side: Side::Sell,
        limit_px: Price(dec("101")),
        remaining_qty: dec("2"),
        qty_step: None,
        min_notional_usd: Decimal::ZERO,
        event_ts_us: ts,
        cfg: &cfg,
        telemetry: &telemetry,
    };
    let d_sell_same = sell_state.on_trade(
        Side::Sell,
        Price(dec("101")),
        Quantity(dec("20")),
        dec("20000"),
        &sell_ctx(1_000),
    );
    assert_eq!(d_sell_same.fill_qty, Decimal::ZERO);
    let d_sell_opp = sell_state.on_trade(
        Side::Buy,
        Price(dec("101")),
        Quantity(dec("12")),
        dec("20000"),
        &sell_ctx(2_000),
    );
    assert_eq!(d_sell_opp.fill_qty, dec("2"));
}
