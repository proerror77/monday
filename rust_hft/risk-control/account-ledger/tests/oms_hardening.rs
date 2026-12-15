//! Integration tests for P0-3 `AccountLedger` OMS hardening:
//! - `CancelRejected` (`AlreadyFilledOrUnknown` -> `PendingFill`, `TransientOrRateLimit` rollback)
//! - Single in-flight cancel per order guard (`CancelPending` / `PendingFill` reject duplicate cancel)
//! - `PendingFill` risk-reservation preservation and 30s timeout reconciliation flagging
//! - Market-time terminal retention (`>= 300s` & `4,096` hard cap) + `processed_fill_ids` /
//!   `processed_fee_ids` leak fix bounded at `<= 16,384` entries.

use account_ledger::{
    AccountLedger, LedgerAction, LedgerError, LedgerOrderState, LedgerTransition,
    LedgerTransitionKind, DEFAULT_MAX_JOURNAL_ID_ENTRIES, DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
    DEFAULT_MIN_TERMINAL_RETENTION_US, DEFAULT_PENDING_FILL_TIMEOUT_US,
};
use hft_core::{OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId};
use ports::{
    CancelRejectKind, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle, OrderIntentSpec,
    OrderStatus,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn limit_envelope(cid: &str, symbol: &str, price: &str, qty: &str) -> OrderIntentEnvelope {
    OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side: Side::Buy,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Limit,
                price: Some(Price(dec(price))),
                time_in_force: TimeInForce::PostOnly,
                strategy_id: "gbdt_wick".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(1_000, 10_000_000),
    )
    .with_client_order_id(cid)
}

fn submit_and_ack(ledger: &mut AccountLedger, cid: &str, oid: &str, ts: u64) {
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(cid, "BTCUSDT", "100", "2"),
            timestamp_us: ts,
        })
        .expect("submit");
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId(oid.to_string()),
            client_order_id: Some(cid.to_string()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("2")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "gbdt_wick".to_string(),
            is_venue_ack: true,
            timestamp_us: ts + 1,
        })
        .expect("ack");
}

#[test]
fn cancel_rejected_already_filled_enters_pending_fill_preserves_risk_and_times_out() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    submit_and_ack(&mut ledger, "cid-pf-1", "oid-pf-1", 1_000);

    // First cancel succeeds -> CancelPending.
    ledger
        .apply(LedgerAction::RequestCancel {
            order_id: OrderId("oid-pf-1".into()),
            timestamp_us: 2_000,
        })
        .expect("first cancel");
    // Second cancel while CancelPending is rejected by single in-flight cancel guard.
    let dup_cancel = ledger.apply(LedgerAction::RequestCancel {
        order_id: OrderId("oid-pf-1".into()),
        timestamp_us: 2_100,
    });
    assert!(matches!(
        dup_cancel,
        Err(LedgerError::InvalidStateTransition {
            from: LedgerOrderState::CancelPending,
            action: "RequestCancel",
            ..
        })
    ));

    // Cancel rejected as AlreadyFilledOrUnknown -> PendingFill.
    let tr = ledger
        .apply(LedgerAction::CancelRejected {
            order_id: OrderId("oid-pf-1".into()),
            kind: CancelRejectKind::AlreadyFilledOrUnknown,
            reason: "Bybit 110001 order not exists or too late to cancel".into(),
            timestamp_us: 3_000,
        })
        .expect("cancel rejected");
    assert!(matches!(
        tr,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::CancelRejected {
                state: LedgerOrderState::PendingFill,
                kind: CancelRejectKind::AlreadyFilledOrUnknown,
                ..
            },
            ..
        }
    ));
    let ord = ledger.order_by_id(&OrderId("oid-pf-1".into())).unwrap();
    assert_eq!(ord.state, LedgerOrderState::PendingFill);
    assert!(ord.state.is_open());
    assert_eq!(ord.state.to_order_status(), OrderStatus::PendingFill);
    assert_eq!(ord.pending_fill_since_us, Some(3_000));
    assert!(ledger.has_pending_fill_orders());

    // Risk exposure MUST stay active and NOT marked cancel_requested (passive exposure preserved!).
    let exposures = ledger.pending_risk_exposures();
    assert_eq!(exposures.len(), 1);
    assert!(!exposures[0].cancel_requested);
    assert_eq!(exposures[0].notional, dec("200"));

    // Duplicate cancel while PendingFill is also rejected.
    assert!(matches!(
        ledger.apply(LedgerAction::RequestCancel {
            order_id: OrderId("oid-pf-1".into()),
            timestamp_us: 3_500,
        }),
        Err(LedgerError::InvalidStateTransition {
            from: LedgerOrderState::PendingFill,
            ..
        })
    ));

    // Market-time pruning NEVER evicts PendingFill even far past 300s.
    let pruned =
        ledger.prune_terminal_orders_at(1_000_000_000, 0, DEFAULT_MIN_TERMINAL_RETENTION_US);
    assert!(pruned.is_empty());
    assert!(ledger.order_by_id(&OrderId("oid-pf-1".into())).is_some());

    // Below 30s timeout: no reconciliation latched.
    assert!(ledger
        .expire_stale_pending_fills(
            3_000 + DEFAULT_PENDING_FILL_TIMEOUT_US - 1,
            DEFAULT_PENDING_FILL_TIMEOUT_US
        )
        .is_empty());
    assert!(ledger.is_risk_ready());

    // At 30s timeout: flags reconciliation once while keeping PendingFill exposure reserved.
    let expired = ledger.expire_stale_pending_fills(
        3_000 + DEFAULT_PENDING_FILL_TIMEOUT_US,
        DEFAULT_PENDING_FILL_TIMEOUT_US,
    );
    assert_eq!(expired, vec![OrderId("oid-pf-1".into())]);
    assert!(!ledger.is_risk_ready());
    assert_eq!(ledger.pending_risk_exposures().len(), 1);
    // Repeated poll does not duplicate exception.
    assert!(ledger
        .expire_stale_pending_fills(
            3_000 + DEFAULT_PENDING_FILL_TIMEOUT_US + 5_000_000,
            DEFAULT_PENDING_FILL_TIMEOUT_US,
        )
        .is_empty());

    // Subsequent late fill settles normally and clears PendingFill count + reservation.
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("oid-pf-1".into()),
            fill_id: "fill-late-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("2")),
            timestamp_us: 40_000_000,
        })
        .expect("late fill settles PendingFill");
    assert!(!ledger.has_pending_fill_orders());
    assert!(ledger.pending_risk_exposures().is_empty());
    assert_eq!(
        ledger
            .order_by_id(&OrderId("oid-pf-1".into()))
            .unwrap()
            .state,
        LedgerOrderState::Filled
    );
}

#[test]
fn cancel_rejected_transient_rolls_back_to_accepted_or_partially_filled() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    submit_and_ack(&mut ledger, "cid-rb-1", "oid-rb-1", 1_000);
    submit_and_ack(&mut ledger, "cid-rb-2", "oid-rb-2", 1_000);

    // Partial fill on order 2 before cancel request.
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("oid-rb-2".into()),
            fill_id: "f-part-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 1_500,
        })
        .expect("partial fill");

    for (index, oid) in ["oid-rb-1", "oid-rb-2"].iter().copied().enumerate() {
        let before = ledger.risk_review_context().unwrap();
        assert!(!before.pending_exposure[index].cancel_requested);
        let notional = before.pending_exposure[index].notional;
        ledger
            .apply(LedgerAction::RequestCancel {
                order_id: OrderId(oid.into()),
                timestamp_us: 2_000,
            })
            .expect("request cancel");
        assert!(ledger.risk_review_context().unwrap().pending_exposure[index].cancel_requested);
        assert!(!ledger.view().pending_risk_exposures()[1 - index].cancel_requested);
        ledger
            .apply(LedgerAction::CancelRejected {
                order_id: OrderId(oid.into()),
                kind: CancelRejectKind::TransientOrRateLimit,
                reason: "rate limit 429".into(),
                timestamp_us: 2_500,
            })
            .expect("rollback");
        let after = ledger.risk_review_context().unwrap();
        assert!(!after.pending_exposure[index].cancel_requested);
        assert_eq!(after.pending_exposure[index].notional, notional);
    }

    assert_eq!(
        ledger
            .order_by_id(&OrderId("oid-rb-1".into()))
            .unwrap()
            .state,
        LedgerOrderState::Accepted
    );
    assert_eq!(
        ledger
            .order_by_id(&OrderId("oid-rb-2".into()))
            .unwrap()
            .state,
        LedgerOrderState::PartiallyFilled
    );
    // Re-canceling now succeeds again!
    ledger
        .apply(LedgerAction::RequestCancel {
            order_id: OrderId("oid-rb-1".into()),
            timestamp_us: 3_000,
        })
        .expect("re-cancel after rollback");
    assert_eq!(
        ledger
            .order_by_id(&OrderId("oid-rb-1".into()))
            .unwrap()
            .state,
        LedgerOrderState::CancelPending
    );
}

#[test]
fn terminal_retention_enforces_300s_window_4096_cap_and_16384_journal_bound() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000000"));

    // 1. Single filled order + fee stays retained before 300s and is pruned (with journal) at >= 300s.
    submit_and_ack(&mut ledger, "cid-age-1", "oid-age-1", 10_000_000);
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("oid-age-1".into()),
            fill_id: "fill-age-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("2")),
            timestamp_us: 10_000_010,
        })
        .expect("fill");
    ledger
        .apply(LedgerAction::ApplyFee {
            order_id: OrderId("oid-age-1".into()),
            fee_id: "fee-age-1".into(),
            amount: dec("0.1"),
            timestamp_us: 10_000_011,
        })
        .expect("fee");

    // 299s later: still retained!
    assert!(ledger
        .prune_terminal_orders_at(
            10_000_010 + DEFAULT_MIN_TERMINAL_RETENTION_US - 1,
            DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
            DEFAULT_MIN_TERMINAL_RETENTION_US,
        )
        .is_empty());
    assert!(ledger.order_by_id(&OrderId("oid-age-1".into())).is_some());
    assert_eq!(ledger.journal().total_id_entries(), 2);

    // 300s later: order AND its fill/fee journal entries are pruned!
    let evicted = ledger.prune_terminal_orders_at(
        10_000_010 + DEFAULT_MIN_TERMINAL_RETENTION_US,
        DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
        DEFAULT_MIN_TERMINAL_RETENTION_US,
    );
    assert_eq!(evicted, vec!["cid-age-1"]);
    assert!(ledger.order_by_id(&OrderId("oid-age-1".into())).is_none());
    assert_eq!(ledger.journal().total_id_entries(), 0);
    assert!(ledger.journal().processed_fill_ids.is_empty());
    assert!(ledger.journal().processed_fee_ids.is_empty());

    // 2. High-volume multi-order burst: 9,000 orders x (1 fill + 1 fee) = 18,000 entries within 9s.
    // Terminal orders stay <= 4,096 and journal id entries stay strictly <= 16,384!
    let base_ts = 1_000_000_000_u64;
    for i in 0..9_000_u64 {
        let cid = format!("cid-burst-{i}");
        let oid = format!("oid-burst-{i}");
        let ts = base_ts + i * 1_000;
        submit_and_ack(&mut ledger, &cid, &oid, ts);
        ledger
            .apply(LedgerAction::ApplyFill {
                order_id: OrderId(oid.clone()),
                fill_id: format!("fill-{i}"),
                price: Price(dec("100")),
                quantity: Quantity(dec("2")),
                timestamp_us: ts + 10,
            })
            .expect("burst fill");
        ledger
            .apply(LedgerAction::ApplyFee {
                order_id: OrderId(oid),
                fee_id: format!("fee-{i}"),
                amount: dec("0.01"),
                timestamp_us: ts + 20,
            })
            .expect("burst fee");
        if i % 256 == 0 {
            let _ = ledger.prune_terminal_orders_at(
                ts + 30,
                DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
                DEFAULT_MIN_TERMINAL_RETENTION_US,
            );
        }
    }
    let _ = ledger.prune_terminal_orders_at(
        base_ts + 9_000_000,
        DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
        DEFAULT_MIN_TERMINAL_RETENTION_US,
    );
    assert!(
        ledger.terminal_order_count() <= DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
        "terminal_order_count={} exceeded cap {}",
        ledger.terminal_order_count(),
        DEFAULT_MAX_RETAINED_TERMINAL_ORDERS
    );
    assert!(
        ledger.journal().total_id_entries() <= DEFAULT_MAX_JOURNAL_ID_ENTRIES,
        "total_id_entries={} exceeded cap {}",
        ledger.journal().total_id_entries(),
        DEFAULT_MAX_JOURNAL_ID_ENTRIES
    );

    // After 300s idle, ALL terminal orders and ALL journal entries drain cleanly to 0!
    let _ = ledger.prune_terminal_orders_at(
        base_ts + 9_000_000 + DEFAULT_MIN_TERMINAL_RETENTION_US + 1_000,
        DEFAULT_MAX_RETAINED_TERMINAL_ORDERS,
        DEFAULT_MIN_TERMINAL_RETENTION_US,
    );
    assert_eq!(ledger.terminal_order_count(), 0);
    assert_eq!(ledger.journal().total_id_entries(), 0);
    assert!(ledger.journal().processed_fill_ids.is_empty());
    assert!(ledger.journal().processed_fee_ids.is_empty());
}

/// Run with `cargo test --release -p hft-account-ledger --test oms_hardening -- --ignored --nocapture`.
#[test]
#[ignore = "synthetic release timing, without a wall-clock test threshold"]
fn reservation_projection_latency() {
    use std::hint::black_box;
    use std::time::Instant;

    let mut ledger = AccountLedger::with_cash_balance(dec("100000"));
    for i in 0..64 {
        submit_and_ack(
            &mut ledger,
            &format!("cid-{i:02}"),
            &format!("oid-{i:02}"),
            1_000,
        );
    }
    let review = |ledger: &AccountLedger| {
        ledger.validate_risk_readiness().unwrap();
        black_box(ledger.account_view());
        black_box(ledger.pending_risk_exposures());
    };
    review(&ledger);
    assert_eq!(ledger.pending_risk_exposures().len(), 64);
    let mut timestamp_us = 2_000;
    for (name, count, target, full_view) in [
        ("review", 50_000, None, false),
        ("cancel_review", 10_000, Some("oid-00"), false),
        ("cancel_review_last", 10_000, Some("oid-63"), false),
        ("cancel_review_view", 4_000, Some("oid-00"), true),
        ("cancel_review_view_last", 4_000, Some("oid-63"), true),
    ] {
        let start = Instant::now();
        for index in 0..count {
            if let Some(id) = target {
                timestamp_us += 1;
                let order_id = OrderId(id.into());
                let action = if index % 2 == 0 {
                    LedgerAction::RequestCancel {
                        order_id,
                        timestamp_us,
                    }
                } else {
                    LedgerAction::CancelRejected {
                        order_id,
                        kind: CancelRejectKind::TransientOrRateLimit,
                        reason: "retry".into(),
                        timestamp_us,
                    }
                };
                ledger.apply(action).unwrap();
            }
            review(black_box(&ledger));
            if full_view {
                black_box(ledger.view());
            }
        }
        let ns = start.elapsed().as_nanos() as f64 / count as f64;
        let exposures = ledger.pending_risk_exposures();
        assert_eq!(exposures.len(), 64);
        assert!(exposures
            .iter()
            .all(|e| !e.cancel_requested && e.notional == dec("200")));
        if let Some(id) = target {
            assert_eq!(
                ledger.order_by_id(&OrderId(id.into())).unwrap().state,
                LedgerOrderState::Accepted
            );
        }
        println!(
            "{name} {ns:.2} ns/op digest={}",
            ledger.view().state_digest()
        );
    }
}

#[test]
#[ignore = "synthetic release timing with a retained snapshot and 256 new reservations"]
fn submit_review_latency() {
    use std::hint::black_box;
    use std::time::Instant;

    for stride in [1, 149] {
        let orders: Vec<_> = (0..256)
            .map(|i| {
                limit_envelope(
                    &format!("cid-{:03}", (i * stride) % 256),
                    "BTCUSDT",
                    "100",
                    "2",
                )
            })
            .collect();
        let mut elapsed = std::time::Duration::ZERO;
        for _ in 0..100 {
            let mut ledger = AccountLedger::with_cash_balance(dec("100000"));
            submit_and_ack(&mut ledger, "cid-000-first", "oid-first", 1_000);
            let snapshot = ledger.view().clone();
            ledger.validate_risk_readiness().unwrap();
            black_box(ledger.pending_risk_exposures());
            let start = Instant::now();
            for (i, envelope) in orders.iter().enumerate() {
                ledger
                    .submit_order_ref(envelope, false, 2_000 + i as u64)
                    .unwrap();
                ledger.validate_risk_readiness().unwrap();
                black_box(ledger.account_view());
                black_box(ledger.pending_risk_exposures());
            }
            elapsed += start.elapsed();
            assert_eq!(snapshot.pending_risk_exposures().len(), 1);
            assert_eq!(ledger.pending_risk_exposures().len(), orders.len() + 1);
        }
        println!(
            "submit_review_stride_{stride} {:.2} ns/op",
            elapsed.as_nanos() as f64 / (100 * orders.len()) as f64
        );
    }
}

#[test]
fn risk_and_snapshot_share_sorted_reservations_without_mutating_older_views() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    submit_and_ack(&mut ledger, "c", "oid-c", 1_000);
    let old = ledger.view().clone();
    for (id, price) in [("a", "10"), ("d", "120"), ("b", "20")] {
        let order = limit_envelope(id, "BTCUSDT", price, "2");
        ledger.risk_review_context().unwrap();
        if id == "b" {
            ledger
                .apply(LedgerAction::SubmitOrder {
                    envelope: order,
                    timestamp_us: 1_500,
                })
                .unwrap();
        } else {
            ledger.submit_order_ref(&order, false, 1_500).unwrap();
        }
        let context = ledger.risk_review_context().unwrap();
        assert!(std::ptr::eq(context.account, context.exposure));
        assert!(std::ptr::eq(context.account, ledger.view().account()));
        assert!(std::ptr::eq(
            context.pending_exposure,
            ledger.view().pending_risk_exposures()
        ));
    }
    let notionals = |ledger: &AccountLedger| {
        ledger
            .pending_risk_exposures()
            .iter()
            .map(|e| e.notional)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        notionals(&ledger),
        [dec("20"), dec("40"), dec("200"), dec("240")]
    );
    assert_eq!(old.pending_risk_exposures().len(), 1);
    assert_eq!(old.pending_risk_exposures()[0].notional, dec("200"));
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("oid-c".into()),
            fill_id: "partial".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 2_000,
        })
        .unwrap();
    assert_eq!(
        ledger.view().pending_risk_exposures()[2].notional,
        dec("150")
    );
    assert_eq!(
        ledger.risk_review_context().unwrap().pending_exposure[2].notional,
        dec("150")
    );
    assert_ne!(
        old.account().cash_balance,
        ledger.view().account().cash_balance
    );

    let mut restored = AccountLedger::new();
    restored
        .import_checkpoint(ledger.export_checkpoint())
        .unwrap();
    assert!(restored.risk_review_context().is_err());
    assert_eq!(notionals(&restored), notionals(&ledger));
    assert!(std::ptr::eq(
        restored.pending_risk_exposures(),
        restored.view().pending_risk_exposures()
    ));
    let encoded = serde_json::to_string(ledger.view()).unwrap();
    let decoded: account_ledger::LedgerView = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.state_digest(), ledger.view().state_digest());
}
