//! Targeted tests for `LedgerCheckpoint`, external order observation, venue ack confirmation,
//! cash/readback updates, IOC reduce-only retry overlap, and lazy `OnceLock` view stability.

use account_ledger::{
    AccountLedger, LedgerAction, LedgerCheckpoint, LedgerError, LedgerOrderState, LedgerTransition,
    LedgerTransitionKind,
};
use hft_core::{
    AccountId, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use ports::{AccountView, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle, OrderIntentSpec};
use rust_decimal::Decimal;
use std::collections::HashSet;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn limit_envelope(
    cid: &str,
    sym: &str,
    side: Side,
    qty: &str,
    price: &str,
    tif: TimeInForce,
    reduce_only: bool,
) -> OrderIntentEnvelope {
    let mut lifecycle = OrderIntentLifecycle::new(1_000, u64::MAX);
    lifecycle.reduce_only = reduce_only;
    let intent = OrderIntent::crypto_spot(
        OrderIntentSpec {
            symbol: Symbol::new(sym),
            side,
            quantity: Quantity(dec(qty)),
            order_type: OrderType::Limit,
            price: Some(Price(dec(price))),
            time_in_force: tif,
            strategy_id: "strat-a".into(),
        },
        Some(VenueId::BYBIT_LINEAR),
    );
    OrderIntentEnvelope::new(intent, lifecycle)
        .with_client_order_id(cid)
        .with_account_id(AccountId("acct-1".into()))
}

#[test]
fn checkpoint_roundtrip_tamper_detection_and_unresolved_guard() {
    let mut src = AccountLedger::with_cash_balance(dec("10000"));
    src.apply(LedgerAction::SubmitOrder {
        envelope: limit_envelope(
            "c1",
            "BTCUSDT",
            Side::Buy,
            "1",
            "60",
            TimeInForce::GTC,
            false,
        ),
        timestamp_us: 10,
    })
    .unwrap();
    src.apply(LedgerAction::AckOrder {
        order_id: OrderId("o1".into()),
        client_order_id: Some("c1".into()),
        account_id: Some(AccountId("acct-1".into())),
        venue: Some(VenueId::BYBIT_LINEAR),
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Buy,
        quantity: Quantity(dec("1")),
        requested_price: Some(Price(dec("60"))),
        strategy_id: "strat-a".into(),
        is_venue_ack: true,
        timestamp_us: 20,
    })
    .unwrap();

    let ckpt = src.export_checkpoint();
    assert!(ckpt.canonical_state_digest.is_some());

    // Tampered cash balance fails digest verification.
    let mut tampered = ckpt.clone();
    tampered.account.cash_balance = dec("999999");
    let mut dst = AccountLedger::new();
    assert!(matches!(
        dst.import_checkpoint(tampered),
        Err(LedgerError::InvalidReconciliationSnapshot(_))
    ));
    assert!(dst.is_pristine());

    // Valid import succeeds, pauses readiness until independent readback.
    dst.import_checkpoint(ckpt.clone()).unwrap();
    assert!(!dst.is_risk_ready());
    assert!(dst.view().reconciliation().recovery_required);
    assert!(dst.view().reconciliation().checkpoint_supplied);
    assert_eq!(
        dst.export_checkpoint().canonical_state_digest,
        ckpt.canonical_state_digest
    );
    assert_eq!(dst.view().open_orders(), src.view().open_orders());

    // Importing a different checkpoint while unresolved active orders exist is rejected.
    let empty_ckpt = LedgerCheckpoint::default();
    assert!(matches!(
        dst.import_checkpoint(empty_ckpt.clone()),
        Err(LedgerError::ReconciliationRequired { .. })
    ));

    // Confirming exchange readback with open order o1 restores readiness.
    let oid = OrderId("o1".into());
    let ex_ids: HashSet<&OrderId> = HashSet::from([&oid]);
    let ex_cids: HashSet<&str> = HashSet::from(["c1"]);
    dst.confirm_exchange_readback(&ex_ids, &ex_cids, 30)
        .unwrap();
    assert!(dst.is_risk_ready());

    // Reconciled replacement can reset state from a clean checkpoint.
    dst.replace_from_reconciled_checkpoint(empty_ckpt).unwrap();
    assert!(!dst.has_active_orders());
}

#[test]
fn external_order_confirm_venue_ack_and_unapproved_modification() {
    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    let t = ledger
        .apply(LedgerAction::ObserveExternalOrder {
            order_id: OrderId("ext-1".into()),
            client_order_id: None,
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "external".into(),
            timestamp_us: 10,
        })
        .unwrap();
    assert!(matches!(
        t,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::ExternalOrderObserved { .. },
            ..
        }
    ));
    assert!(!ledger.is_risk_ready());
    assert!(ledger
        .order_by_id(&OrderId("ext-1".into()))
        .unwrap()
        .client_order_id_opt()
        .is_none());

    // ConfirmVenueAck transitions PendingNew -> Accepted, then ignores duplicate ack after fill.
    let ack = ledger
        .apply(LedgerAction::ConfirmVenueAck {
            order_id: OrderId("ext-1".into()),
            timestamp_us: 15,
        })
        .unwrap();
    assert!(matches!(
        ack,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::VenueAckConfirmed {
                state: LedgerOrderState::Accepted,
                ..
            },
            ..
        }
    ));
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ext-1".into()),
            fill_id: "f1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.4")),
            timestamp_us: 20,
        })
        .unwrap();
    let dup_ack = ledger
        .apply(LedgerAction::ConfirmVenueAck {
            order_id: OrderId("ext-1".into()),
            timestamp_us: 25,
        })
        .unwrap();
    assert!(matches!(dup_ack, LedgerTransition::DuplicateIgnored { .. }));
    assert_eq!(
        ledger.order_by_id(&OrderId("ext-1".into())).unwrap().state,
        LedgerOrderState::PartiallyFilled
    );

    // Record unapproved venue modification updates qty/price and appends exception.
    ledger
        .record_unapproved_venue_modification(
            &OrderId("ext-1".into()),
            Some(Quantity(dec("2"))),
            Some(Price(dec("120"))),
            30,
            "venue increased qty".into(),
            None,
        )
        .unwrap();
    let ord = ledger.order_by_id(&OrderId("ext-1".into())).unwrap();
    assert_eq!(ord.original_qty.0, dec("2"));
    assert_eq!(ord.limit_price, Some(Price(dec("120"))));
    assert!(!ord.has_approved_reservation);
    assert_eq!(ledger.reconciliation_exceptions().len(), 1);
}

#[test]
fn ioc_reduce_only_retry_allowed_while_gtc_overlap_rejected() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "open-1",
                "BTCUSDT",
                Side::Buy,
                "0.2",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 1,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("o-open".into()),
            client_order_id: Some("open-1".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("0.2")),
            requested_price: Some(Price(dec("50000"))),
            strategy_id: "strat-a".into(),
            is_venue_ack: true,
            timestamp_us: 2,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o-open".into()),
            fill_id: "fill-open".into(),
            price: Price(dec("50000")),
            quantity: Quantity(dec("0.2")),
            timestamp_us: 3,
        })
        .unwrap();

    // Two concurrent IOC reduce-only retries up to position size (0.2) succeed.
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ioc-0",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "49900",
                TimeInForce::IOC,
                true,
            ),
            timestamp_us: 4,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ioc-1",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "49800",
                TimeInForce::IOC,
                true,
            ),
            timestamp_us: 5,
        })
        .unwrap();

    // A resting GTC reduce-only order overlapping active IOC reduce-only still fails closed.
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "gtc-0",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "50100",
                TimeInForce::GTC,
                true,
            ),
            timestamp_us: 6,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::ReduceOnlyRejected { .. }));
}

#[test]
fn ioc_stop_loss_allowed_after_tp_cancel_even_while_awaiting_readback_while_open_tp_and_gtc_blocked(
) {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "open-1",
                "BTCUSDT",
                Side::Buy,
                "0.2",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 1,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("o-open".into()),
            client_order_id: Some("open-1".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("0.2")),
            requested_price: Some(Price(dec("50000"))),
            strategy_id: "strat-a".into(),
            is_venue_ack: true,
            timestamp_us: 2,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o-open".into()),
            fill_id: "fill-open".into(),
            price: Price(dec("50000")),
            quantity: Quantity(dec("0.2")),
            timestamp_us: 3,
        })
        .unwrap();

    // Place resting PostOnly reduce_only TP.
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "tp-1",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "51000",
                TimeInForce::PostOnly,
                true,
            ),
            timestamp_us: 4,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("o-tp".into()),
            client_order_id: Some("tp-1".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("0.2")),
            requested_price: Some(Price(dec("51000"))),
            strategy_id: "strat-a".into(),
            is_venue_ack: true,
            timestamp_us: 5,
        })
        .unwrap();

    // While TP is open, IOC SL is blocked.
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "sl-early",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "49000",
                TimeInForce::IOC,
                true
            ),
            timestamp_us: 6,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // Unproven cancel transitions TP to Canceled with awaiting_final_readback=true.
    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("o-tp".into()),
            final_venue_proof: false,
            timestamp_us: 7,
        })
        .unwrap();

    // Resting GTC reduce_only still blocked by unproven canceled TP.
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "gtc-after-cancel",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "50500",
                TimeInForce::GTC,
                true
            ),
            timestamp_us: 8,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // Non-resting IOC SL succeeds immediately after TP OrderCanceled!
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "sl-ioc",
                "BTCUSDT",
                Side::Sell,
                "0.2",
                "49000",
                TimeInForce::IOC,
                true,
            ),
            timestamp_us: 9,
        })
        .unwrap();
}

#[test]
fn lazy_view_pointer_stability_and_cash_readback_actions() {
    let mut ledger = AccountLedger::new();
    assert!(!ledger.has_snapshot_readers());

    ledger
        .apply(LedgerAction::UpdateCashBalance {
            cash_balance: dec("500"),
        })
        .unwrap();
    assert!(ledger.is_account_dirty());
    assert!(!ledger.publish_snapshot_if_dirty_and_observed());

    // Pointer stability across repeated view() borrows without mutation.
    let ptr1 = ledger.view() as *const _;
    let ptr2 = ledger.view() as *const _;
    assert_eq!(ptr1, ptr2);
    assert_eq!(ledger.view().account().cash_balance, dec("500"));

    // Attaching a reader enables observed dirty publishing.
    let reader = ledger.snapshot_reader();
    assert!(ledger.has_snapshot_readers());
    assert!(ledger.publish_snapshot_if_dirty_and_observed());
    assert_eq!(reader.load().account().cash_balance, dec("500"));

    let readback = AccountView {
        cash_balance: dec("750"),
        high_water_mark: dec("750"),
        ..Default::default()
    };
    ledger
        .apply(LedgerAction::PublishAccountReadback {
            account_view: readback,
            observed_at_us: 99,
        })
        .unwrap();
    assert_eq!(ledger.view().account().cash_balance, dec("750"));
}
