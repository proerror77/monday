//! Targeted tests for `LedgerCheckpoint`, external order observation, venue ack confirmation,
//! cash/readback updates, IOC reduce-only retry overlap, and lazy `OnceLock` view stability.

use account_ledger::{
    AccountLedger, LedgerAction, LedgerCheckpoint, LedgerError, LedgerOrderState, LedgerTransition,
    LedgerTransitionKind,
};
use hft_core::{
    AccountId, AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity,
    Side, Symbol, TimeInForce, VenueId,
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

#[test]
fn reconcile_rejects_unbound_pending_new_and_duplicate_client_id_orders() {
    use ports::{OpenOrder, OrderStatus};

    // Case 2A: unbound PendingNew must fail both reconcile_open_orders_report and ReconcileSnapshot.
    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "cid-queued",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 1,
        })
        .unwrap();
    let ex_unbound = OpenOrder {
        order_id: OrderId("ex-unbound".into()),
        client_order_id: Some("cid-queued".into()),
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        original_quantity: Quantity(dec("1")),
        remaining_quantity: Quantity(dec("1")),
        filled_quantity: Quantity::zero(),
        price: Some(Price(dec("100"))),
        status: OrderStatus::Accepted,
        created_at: 1,
        updated_at: 2,
    };
    let report = ledger.reconcile_open_orders_report(std::slice::from_ref(&ex_unbound));
    assert_eq!(report.exchange_only, vec![OrderId("ex-unbound".into())]);
    assert!(report.local_only.is_empty());

    ledger.require_recovery();
    let transition = ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![ex_unbound],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: 10,
        })
        .unwrap();
    assert!(matches!(
        transition,
        account_ledger::LedgerTransition::Committed {
            kind: account_ledger::LedgerTransitionKind::Reconciled {
                exchange_reconciled: false,
                mismatch_count: 2,
                ..
            },
            ..
        }
    ));
    assert!(ledger.view().reconciliation().recovery_required);
    assert!(!ledger.is_risk_ready());

    // Case 2B: bound order + ghost exchange order sharing client_order_id (and venue_order_history 1-to-1 guard).
    let mut bound_ledger = AccountLedger::with_cash_balance(dec("1000"));
    bound_ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "cid-1",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 1,
        })
        .unwrap();
    bound_ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ex-real".into()),
            client_order_id: Some("cid-1".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-a".into(),
            is_venue_ack: true,
            timestamp_us: 2,
        })
        .unwrap();
    bound_ledger
        .replace_venue_order_id(&OrderId("ex-real".into()), "ex-old-alias".into())
        .unwrap();
    bound_ledger
        .replace_venue_order_id(&OrderId("ex-real".into()), "ex-current-alias".into())
        .unwrap();
    let make_ex = |oid: &str| OpenOrder {
        order_id: OrderId(oid.into()),
        client_order_id: Some("cid-1".into()),
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        original_quantity: Quantity(dec("1")),
        remaining_quantity: Quantity(dec("1")),
        filled_quantity: Quantity::zero(),
        price: Some(Price(dec("100"))),
        status: OrderStatus::Accepted,
        created_at: 1,
        updated_at: 3,
    };
    // Ghost ID not in order_id or venue_order_history -> exchange_only.
    let rep_ghost =
        bound_ledger.reconcile_open_orders_report(&[make_ex("ex-real"), make_ex("ex-ghost")]);
    assert_eq!(rep_ghost.exchange_only, vec![OrderId("ex-ghost".into())]);
    // Historical alias alone matches 1-to-1 via venue_order_history.
    let rep_hist_single = bound_ledger.reconcile_open_orders_report(&[make_ex("ex-old-alias")]);
    assert!(rep_hist_single.exchange_only.is_empty());
    assert!(rep_hist_single.local_only.is_empty());
    // Simultaneous primary + historical alias violates 1-to-1 -> second pushed to exchange_only.
    let rep_dup =
        bound_ledger.reconcile_open_orders_report(&[make_ex("ex-real"), make_ex("ex-old-alias")]);
    assert_eq!(rep_dup.exchange_only, vec![OrderId("ex-old-alias".into())]);
}

#[test]
fn confirm_exchange_readback_increments_sequence_and_validate_checkpoint_enforces_qty_invariants() {
    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "cid-seq",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 1,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-seq".into()),
            client_order_id: Some("cid-seq".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-a".into(),
            is_venue_ack: true,
            timestamp_us: 2,
        })
        .unwrap();
    let valid_ckpt = ledger.export_checkpoint();

    // P2-3a: remaining_qty mismatch must be rejected even when re-sealed.
    let mut bad_rem = valid_ckpt.clone();
    bad_rem.orders.get_mut("cid-seq").unwrap().remaining_qty = Quantity(dec("0.5"));
    bad_rem = bad_rem.seal();
    assert!(matches!(
        AccountLedger::new().import_checkpoint(bad_rem),
        Err(LedgerError::InvalidReconciliationSnapshot(_))
    ));

    // P2-3b: filled_qty > original_qty without notional_contract must be rejected even when re-sealed.
    let mut bad_overfill = valid_ckpt.clone();
    {
        let ord = bad_overfill.orders.get_mut("cid-seq").unwrap();
        ord.filled_qty = Quantity(dec("2"));
        ord.remaining_qty = Quantity::zero();
    }
    bad_overfill = bad_overfill.seal();
    assert!(matches!(
        AccountLedger::new().import_checkpoint(bad_overfill),
        Err(LedgerError::InvalidReconciliationSnapshot(_))
    ));

    // P2-3c: external_client_id_absent without bound order_id must be rejected even when re-sealed.
    let mut bad_ext = valid_ckpt;
    {
        let ord = bad_ext.orders.get_mut("cid-seq").unwrap();
        ord.order_id = None;
        ord.state = account_ledger::LedgerOrderState::PendingNew;
        ord.external_client_id_absent = true;
    }
    bad_ext = bad_ext.seal();
    assert!(matches!(
        AccountLedger::new().import_checkpoint(bad_ext),
        Err(LedgerError::InvalidReconciliationSnapshot(_))
    ));

    // P2-1: confirm_exchange_readback increments ledger_sequence monotonically on state change.
    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("ord-seq".into()),
            final_venue_proof: false,
            timestamp_us: 3,
        })
        .unwrap();
    let seq_before = ledger.sequence();
    let empty_oids = HashSet::new();
    let empty_cids = HashSet::new();
    let released = ledger
        .confirm_exchange_readback(&empty_oids, &empty_cids, 100)
        .unwrap();
    assert_eq!(released, 1);
    assert_eq!(ledger.sequence(), seq_before + 1);
    assert_eq!(ledger.view().ledger_sequence(), seq_before + 1);
    // Repeated no-op confirmation at identical timestamp does not advance sequence.
    let released_again = ledger
        .confirm_exchange_readback(&empty_oids, &empty_cids, 100)
        .unwrap();
    assert_eq!(released_again, 0);
    assert_eq!(ledger.sequence(), seq_before + 1);
}

#[test]
fn ledger_read_view_exposes_open_and_retained_terminal_orders_without_clone() {
    use ports::LedgerReadView;

    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    let sym = Symbol::new("BTCUSDT");
    let oid = OrderId("ord-lrv-1".into());
    let mut env = OrderIntentEnvelope::new(
        OrderIntent {
            symbol: sym.clone(),
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Perp,
            compliance_context: ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            order_type: OrderType::Limit,
            price: Some(Price(dec("100"))),
            time_in_force: TimeInForce::PostOnly,
            strategy_id: "strategy-b-v2".into(),
            target_venue: Some(VenueId::BYBIT_LINEAR),
        },
        OrderIntentLifecycle::new(1, u64::MAX),
    );
    env.client_order_id = "cid-lrv-1".into();
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: 1,
        })
        .unwrap();

    // PendingNew: open in AccountLedger, client order is open before venue OrderId binding.
    assert!(LedgerReadView::is_client_order_open(&ledger, "cid-lrv-1"));
    assert!(LedgerReadView::has_open_order_for_symbol(&ledger, &sym));
    assert!(LedgerReadView::has_open_order_for_strategy_symbol(
        &ledger,
        "strategy-b-v2",
        &sym
    ));
    assert!(!LedgerReadView::has_open_order_for_strategy_symbol(
        &ledger,
        "other-strategy",
        &sym
    ));
    assert!(LedgerReadView::order_id_for_client(&ledger, "cid-lrv-1").is_none());
    assert_eq!(LedgerReadView::equity(&ledger), dec("1000"));

    // Ack binds client_order_id -> order_id.
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: oid.clone(),
            client_order_id: Some("cid-lrv-1".into()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: sym.clone(),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strategy-b-v2".into(),
            is_venue_ack: true,
            timestamp_us: 2,
        })
        .unwrap();
    assert!(LedgerReadView::is_client_order_open(&ledger, "cid-lrv-1"));
    assert_eq!(
        LedgerReadView::order_id_for_client(&ledger, "cid-lrv-1"),
        Some(&oid)
    );
    let open_summary = LedgerReadView::order_info_by_id(&ledger, &oid).expect("open summary");
    assert_eq!(open_summary.client_order_id, Some("cid-lrv-1"));
    assert_eq!(open_summary.strategy_id, "strategy-b-v2");
    assert_eq!(open_summary.side, Side::Buy);
    assert_eq!(open_summary.tif, TimeInForce::PostOnly);
    assert!(!open_summary.reduce_only);
    assert!(open_summary.is_open);
    assert!(open_summary.locally_admitted);

    // LedgerView snapshot retains inherent open-order query helpers for cross-thread readers.
    let view = ledger.view();
    assert!(view.has_open_order_for_strategy_symbol("strategy-b-v2", &sym));

    // Full fill transitions order to terminal Filled; AccountLedger retains order_info_by_id
    // for OrderCompleted/Fill correlation while has_open_order_for_symbol & is_client_order_open become false.
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: oid.clone(),
            fill_id: "fill-lrv-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 3,
        })
        .unwrap();
    assert_eq!(LedgerReadView::position_qty(&ledger, &sym), dec("1"));
    assert!(!LedgerReadView::has_open_order_for_symbol(&ledger, &sym));
    assert!(!LedgerReadView::is_client_order_open(&ledger, "cid-lrv-1"));
    let terminal_summary =
        LedgerReadView::order_info_by_id(&ledger, &oid).expect("retained terminal summary");
    assert_eq!(terminal_summary.client_order_id, Some("cid-lrv-1"));
    assert!(!terminal_summary.is_open);
    assert!(terminal_summary.locally_admitted);
    assert_eq!(LedgerReadView::equity(&ledger), dec("1000"));
}

#[test]
fn ledger_read_view_external_order_preserves_absent_client_id_and_non_local_provenance() {
    use ports::LedgerReadView;

    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    let sym = Symbol::new("ETHUSDT");
    let ext_no_cid = OrderId("ext-99".into());
    let ext_with_cid = OrderId("ext-100".into());

    // External order with client_order_id: None must never leak synthetic "__external__:<oid>".
    ledger
        .apply(LedgerAction::ObserveExternalOrder {
            order_id: ext_no_cid.clone(),
            client_order_id: None,
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: sym.clone(),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "external".into(),
            timestamp_us: 10,
        })
        .unwrap();
    let s1 = LedgerReadView::order_info_by_id(&ledger, &ext_no_cid).expect("external order");
    assert_eq!(s1.client_order_id, None);
    assert!(!s1.locally_admitted);
    assert!(s1.is_open);
    assert!(LedgerReadView::order_id_for_client(&ledger, "__external__:ext-99").is_none());
    assert!(!LedgerReadView::is_client_order_open(
        &ledger,
        "__external__:ext-99"
    ));

    // External order carrying client_order_id: Some("foreign-client-id") still reports locally_admitted == false.
    ledger
        .apply(LedgerAction::ObserveExternalOrder {
            order_id: ext_with_cid.clone(),
            client_order_id: Some("foreign-client-id".into()),
            account_id: Some(AccountId("acct-1".into())),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: sym.clone(),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "probability".into(),
            timestamp_us: 11,
        })
        .unwrap();
    let s2 = LedgerReadView::order_info_by_id(&ledger, &ext_with_cid).expect("foreign cid order");
    assert_eq!(s2.client_order_id, Some("foreign-client-id"));
    assert!(!s2.locally_admitted);
    assert!(s2.is_open);

    // Full fill on ext_no_cid retains terminal summary with is_open == false and client_order_id == None.
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: ext_no_cid.clone(),
            fill_id: "ext-fill-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 12,
        })
        .unwrap();
    let terminal =
        LedgerReadView::order_info_by_id(&ledger, &ext_no_cid).expect("retained terminal external");
    assert_eq!(terminal.client_order_id, None);
    assert!(!terminal.is_open);
    assert!(!terminal.locally_admitted);
}
