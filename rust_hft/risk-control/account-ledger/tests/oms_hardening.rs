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

    for oid in ["oid-rb-1", "oid-rb-2"] {
        ledger
            .apply(LedgerAction::RequestCancel {
                order_id: OrderId(oid.into()),
                timestamp_us: 2_000,
            })
            .expect("request cancel");
        ledger
            .apply(LedgerAction::CancelRejected {
                order_id: OrderId(oid.into()),
                kind: CancelRejectKind::TransientOrRateLimit,
                reason: "rate limit 429".into(),
                timestamp_us: 2_500,
            })
            .expect("rollback");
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
