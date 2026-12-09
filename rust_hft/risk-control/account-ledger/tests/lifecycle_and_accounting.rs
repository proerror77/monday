use account_ledger::{
    AccountLedger, LedgerAction, LedgerError, LedgerInstrument, LedgerOrderState, LedgerTransition,
    LedgerTransitionKind, RejectionOrigin,
};
use hft_core::{
    AccountId, AssetClass, DecimalStep, InstrumentPrecision, LocalReceiveTimestamp, LotQty,
    OrderId, OrderType, Price, ProductType, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use ports::{
    AccountView, ExecutionPriceReference, OpenOrder, OrderIntent, OrderIntentEnvelope,
    OrderIntentLifecycle, OrderIntentSpec, OrderStatus, Position,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn limit_envelope(
    cid: &str,
    symbol: &str,
    side: Side,
    qty: &str,
    price: &str,
    tif: TimeInForce,
    reduce_only: bool,
) -> OrderIntentEnvelope {
    let mut lifecycle = OrderIntentLifecycle::new(1_000, 10_000_000);
    lifecycle.reduce_only = reduce_only;
    OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Limit,
                price: Some(Price(dec(price))),
                time_in_force: tif,
                strategy_id: "strat-gbdt".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        lifecycle,
    )
    .with_client_order_id(cid)
    .with_account_id(AccountId::from("acct:paper-bybit"))
}

fn market_envelope(
    cid: &str,
    symbol: &str,
    side: Side,
    qty: &str,
    ref_price: &str,
    max_slippage_bps: i32,
    reduce_only: bool,
) -> OrderIntentEnvelope {
    let mut lifecycle = OrderIntentLifecycle::new(1_000, 10_000_000);
    lifecycle.reduce_only = reduce_only;
    lifecycle.max_slippage_bps = Some(max_slippage_bps);
    let mut env = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Market,
                price: None,
                time_in_force: TimeInForce::IOC,
                strategy_id: "strat-gbdt".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        lifecycle,
    )
    .with_client_order_id(cid)
    .with_account_id(AccountId::from("acct:paper-bybit"));
    env.price_reference = Some(ExecutionPriceReference {
        venue: VenueId::BYBIT_LINEAR,
        symbol: Symbol::new(symbol),
        side,
        price: Price(dec(ref_price)),
        book_sequence: 1,
        received_at: LocalReceiveTimestamp::new(1_000),
    });
    env
}

fn ack_action(
    ids: (&str, &str),
    symbol: &str,
    side: Side,
    qty: &str,
    price: Option<&str>,
    is_venue_ack: bool,
    ts: u64,
) -> LedgerAction {
    let (cid, oid) = ids;
    LedgerAction::AckOrder {
        order_id: OrderId(oid.to_string()),
        client_order_id: Some(cid.to_string()),
        account_id: Some(AccountId::from("acct:paper-bybit")),
        venue: Some(VenueId::BYBIT_LINEAR),
        symbol: Symbol::new(symbol),
        side,
        quantity: Quantity(dec(qty)),
        requested_price: price.map(|p| Price(dec(p))),
        strategy_id: "strat-gbdt".to_string(),
        is_venue_ack,
        timestamp_us: ts,
    }
}

#[test]
fn full_order_lifecycle_submit_ack_partial_fill_complete_and_zero_copy_view() {
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:paper-bybit"),
        VenueId::BYBIT_LINEAR,
        dec("10000"),
        1_000,
    );
    let precision = InstrumentPrecision::new(
        DecimalStep::from_str_exact("0.1").unwrap(),
        DecimalStep::from_str_exact("0.001").unwrap(),
        LotQty::from_lots(1),
        None,
        dec("5"),
        None,
    )
    .unwrap();
    ledger.register_instrument(LedgerInstrument {
        symbol: Symbol::new("BTCUSDT"),
        venue_symbol: "BTCUSDT".to_string(),
        venue: VenueId::BYBIT_LINEAR,
        asset_class: AssetClass::Crypto,
        product_type: ProductType::Perp,
        precision: Some(precision),
    });

    // Zero-copy view pointer stability check
    let p1 = ledger.view() as *const _;
    let p2 = ledger.view() as *const _;
    assert_eq!(p1, p2);
    assert_eq!(ledger.sequence(), 0);
    assert!(!ledger.publish_snapshot_if_dirty());

    // 1. SubmitOrder
    let t1 = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "cid-1",
                "BTCUSDT",
                Side::Buy,
                "0.020",
                "50000",
                TimeInForce::PostOnly,
                false,
            ),
            timestamp_us: 2_000,
        })
        .unwrap();
    assert_eq!(t1.sequence(), 1);
    assert_eq!(ledger.view().open_orders().len(), 1);
    assert_eq!(
        ledger.view().open_order_by_client("cid-1").unwrap().state,
        LedgerOrderState::PendingNew
    );
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);
    assert!(ledger.view().pending_risk_exposures()[0].is_passive_post_only);
    assert!(!ledger.view().pending_risk_exposures()[0].reduce_only);
    assert!(!ledger.view().pending_risk_exposures()[0].cancel_requested);

    // Duplicate client_order_id rejected with zero mutation
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "cid-1",
                "BTCUSDT",
                Side::Buy,
                "0.020",
                "50000",
                TimeInForce::PostOnly,
                false,
            ),
            timestamp_us: 2_100,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::DuplicateClientOrderId(_)));
    assert_eq!(ledger.sequence(), 1);

    // 2. OrderNew binding (is_venue_ack = false) -> stays PendingNew with bound OrderId
    let t2 = ledger
        .apply(ack_action(
            ("cid-1", "ord-1"),
            "BTCUSDT",
            Side::Buy,
            "0.020",
            Some("50000"),
            false,
            2_500,
        ))
        .unwrap();
    assert_eq!(t2.sequence(), 2);
    assert_eq!(
        ledger
            .view()
            .open_order(&OrderId("ord-1".into()))
            .unwrap()
            .state,
        LedgerOrderState::PendingNew
    );

    // 3. Venue Ack (is_venue_ack = true) -> Accepted
    let t3 = ledger
        .apply(ack_action(
            ("cid-1", "ord-1"),
            "BTCUSDT",
            Side::Buy,
            "0.020",
            Some("50000"),
            true,
            3_000,
        ))
        .unwrap();
    assert_eq!(t3.sequence(), 3);
    assert_eq!(
        ledger
            .view()
            .open_order(&OrderId("ord-1".into()))
            .unwrap()
            .state,
        LedgerOrderState::Accepted
    );

    // 4. Partial fill 0.008 @ 49900
    let t4 = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-1".into()),
            fill_id: "fill-1".into(),
            price: Price(dec("49900")),
            quantity: Quantity(dec("0.008")),
            timestamp_us: 4_000,
        })
        .unwrap();
    assert_eq!(
        t4,
        LedgerTransition::Committed {
            sequence: 4,
            kind: LedgerTransitionKind::FillApplied {
                order_id: OrderId("ord-1".into()),
                fill_id: "fill-1".into(),
                order_state: LedgerOrderState::PartiallyFilled,
                realized_pnl_delta: Decimal::ZERO,
                position_closed: false,
            }
        }
    );
    let pos = ledger.view().position(&Symbol::new("BTCUSDT")).unwrap();
    assert_eq!(pos.quantity, dec("0.008"));
    assert_eq!(pos.lot_qty, Some(LotQty::from_lots(8)));
    assert_eq!(pos.vwap_price, dec("49900"));
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);
    assert_eq!(
        ledger.view().pending_risk_exposures()[0].quantity.0,
        dec("0.012")
    );

    // 5. Final fill 0.012 @ 50000
    let t5 = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-1".into()),
            fill_id: "fill-2".into(),
            price: Price(dec("50000")),
            quantity: Quantity(dec("0.012")),
            timestamp_us: 5_000,
        })
        .unwrap();
    assert_eq!(t5.sequence(), 5);
    assert!(ledger.view().open_orders().is_empty());
    assert!(ledger.view().pending_risk_exposures().is_empty());
    assert_eq!(ledger.terminal_order_count(), 1);

    let pos = ledger.view().position(&Symbol::new("BTCUSDT")).unwrap();
    assert_eq!(pos.quantity, dec("0.020"));
    assert_eq!(pos.lot_qty, Some(LotQty::from_lots(20)));
    // Weighted avg: (0.008 * 49900 + 0.012 * 50000) / 0.020 = 49960
    assert_eq!(pos.vwap_price, dec("49960"));
    // Cash: 10000 - (0.008*49900 + 0.012*50000) = 10000 - 999.2 = 9000.8
    assert_eq!(ledger.view().account().cash_balance, dec("9000.8"));
    // Unrealized at fill mark 50000: (50000 - 49960) * 0.020 = 0.8
    assert_eq!(pos.unrealized_pnl, dec("0.8"));
    assert_eq!(ledger.view().equity(), dec("10000.8"));

    // Snapshot dirty publication
    let reader = ledger.snapshot_reader();
    assert_eq!(reader.load().ledger_sequence(), 0);
    assert!(ledger.publish_snapshot_if_dirty());
    assert!(!ledger.publish_snapshot_if_dirty());
    assert_eq!(reader.load().ledger_sequence(), 5);
    assert_eq!(reader.load().state_digest(), ledger.view().state_digest());
}

#[test]
fn reduce_only_cap_enforced_for_flat_long_and_short() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    let sym = Symbol::new("ETHUSDT");

    // Flat rejects both Buy and Sell reduce_only
    for side in [Side::Buy, Side::Sell] {
        let err = ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: limit_envelope(
                    "ro-flat",
                    "ETHUSDT",
                    side,
                    "1",
                    "3000",
                    TimeInForce::IOC,
                    true,
                ),
                timestamp_us: 100,
            })
            .unwrap_err();
        assert!(matches!(err, LedgerError::ReduceOnlyRejected { .. }));
        assert_eq!(ledger.sequence(), 0);
    }

    // Open long +2.0 ETH
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "open-long",
                "ETHUSDT",
                Side::Buy,
                "2",
                "3000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 200,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("open-long", "ord-long"),
            "ETHUSDT",
            Side::Buy,
            "2",
            Some("3000"),
            true,
            210,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-long".into()),
            fill_id: "f-open".into(),
            price: Price(dec("3000")),
            quantity: Quantity(dec("2")),
            timestamp_us: 220,
        })
        .unwrap();

    // Same-side Buy reduce_only rejected
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ro-same",
                "ETHUSDT",
                Side::Buy,
                "1",
                "3000",
                TimeInForce::GTC,
                true,
            ),
            timestamp_us: 300,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // Oversized Sell reduce_only (2.01 > 2.0) rejected
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ro-over",
                "ETHUSDT",
                Side::Sell,
                "2.01",
                "3050",
                TimeInForce::GTC,
                true,
            ),
            timestamp_us: 310,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // Exact Sell reduce_only (2.0 <= 2.0) accepted; PostOnly + reduce_only => is_passive_post_only=false
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ro-close",
                "ETHUSDT",
                Side::Sell,
                "2",
                "3100",
                TimeInForce::PostOnly,
                true,
            ),
            timestamp_us: 320,
        })
        .unwrap();
    let exp = &ledger.view().pending_risk_exposures()[0];
    assert!(exp.reduce_only);
    assert!(!exp.is_passive_post_only);

    // Fill close -> ZERO phantom position!
    ledger
        .apply(ack_action(
            ("ro-close", "ord-close"),
            "ETHUSDT",
            Side::Sell,
            "2",
            Some("3100"),
            true,
            330,
        ))
        .unwrap();
    let close_tx = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-close".into()),
            fill_id: "f-close".into(),
            price: Price(dec("3100")),
            quantity: Quantity(dec("2")),
            timestamp_us: 340,
        })
        .unwrap();
    assert!(matches!(
        close_tx,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::FillApplied {
                position_closed: true,
                realized_pnl_delta,
                ..
            },
            ..
        } if realized_pnl_delta == dec("200")
    ));
    assert!(ledger.view().position(&sym).is_none());
    assert!(ledger.view().positions().is_empty());
    assert!(!ledger.view().account().positions.contains_key(&sym));
    assert_eq!(ledger.view().account().realized_pnl, dec("200"));
    assert_eq!(ledger.view().account().cash_balance, dec("10200"));

    // Open short -1.5 ETH and verify Buy reduce_only works while Sell / oversized Buy fail
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "open-short",
                "ETHUSDT",
                Side::Sell,
                "1.5",
                "3100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 400,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("open-short", "ord-short"),
            "ETHUSDT",
            Side::Sell,
            "1.5",
            Some("3100"),
            true,
            410,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-short".into()),
            fill_id: "f-short".into(),
            price: Price(dec("3100")),
            quantity: Quantity(dec("1.5")),
            timestamp_us: 420,
        })
        .unwrap();
    assert_eq!(ledger.view().position(&sym).unwrap().quantity, dec("-1.5"));

    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ro-short-over",
                "ETHUSDT",
                Side::Buy,
                "1.6",
                "3000",
                TimeInForce::IOC,
                true,
            ),
            timestamp_us: 430,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "ro-short-ok",
                "ETHUSDT",
                Side::Buy,
                "1.5",
                "3000",
                TimeInForce::IOC,
                true,
            ),
            timestamp_us: 440,
        })
        .unwrap();
}

#[test]
fn position_flip_long_to_short_computes_exact_vwap_and_realized_pnl() {
    let mut ledger = AccountLedger::with_cash_balance(dec("5000"));
    // Buy 1.0 @ 100
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c1",
                "SOLUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("c1", "o1"),
            "SOLUSDT",
            Side::Buy,
            "1",
            Some("100"),
            true,
            20,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o1".into()),
            fill_id: "f1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 30,
        })
        .unwrap();

    // Sell 2.5 @ 110 -> closes +1.0 (+10 realized PnL) and flips to -1.5 @ vwap 110
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c2",
                "SOLUSDT",
                Side::Sell,
                "2.5",
                "110",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 40,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("c2", "o2"),
            "SOLUSDT",
            Side::Sell,
            "2.5",
            Some("110"),
            true,
            50,
        ))
        .unwrap();
    let flip = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o2".into()),
            fill_id: "f2".into(),
            price: Price(dec("110")),
            quantity: Quantity(dec("2.5")),
            timestamp_us: 60,
        })
        .unwrap();
    assert!(matches!(
        flip,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::FillApplied {
                realized_pnl_delta,
                position_closed: false,
                ..
            },
            ..
        } if realized_pnl_delta == dec("10")
    ));
    let pos = ledger.view().position(&Symbol::new("SOLUSDT")).unwrap();
    assert_eq!(pos.quantity, dec("-1.5"));
    assert_eq!(pos.vwap_price, dec("110"));
    assert_eq!(pos.realized_pnl, dec("10"));
    assert_eq!(ledger.view().account().realized_pnl, dec("10"));
    assert_eq!(ledger.view().account().cash_balance, dec("5175"));
    assert_eq!(ledger.view().equity(), dec("5010"));
}

#[test]
fn fill_and_fee_idempotency_separate_namespaces_and_fail_closed_recovery() {
    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c1",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("c1", "o1"),
            "BTCUSDT",
            Side::Buy,
            "1",
            Some("100"),
            true,
            20,
        ))
        .unwrap();

    // Fill with id "evt-1"
    let seq_after_fill = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o1".into()),
            fill_id: "evt-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 30,
        })
        .unwrap()
        .sequence();
    assert_eq!(seq_after_fill, 3);

    // Duplicate fill ignored with zero sequence/balance/position mutation
    let dup_fill = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("o1".into()),
            fill_id: "evt-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 31,
        })
        .unwrap();
    assert_eq!(
        dup_fill,
        LedgerTransition::DuplicateIgnored {
            sequence: 3,
            order_id: OrderId("o1".into()),
            event_id: "evt-1".into(),
        }
    );
    assert_eq!(ledger.sequence(), 3);
    assert_eq!(ledger.view().account().cash_balance, dec("950"));

    // Fee with SAME id "evt-1" succeeds because fee namespace is separate from fill namespace
    let fee_tx = ledger
        .apply(LedgerAction::ApplyFee {
            order_id: OrderId("o1".into()),
            fee_id: "evt-1".into(),
            amount: dec("0.25"),
            timestamp_us: 32,
        })
        .unwrap();
    assert_eq!(fee_tx.sequence(), 4);
    assert_eq!(ledger.view().total_fees(), dec("0.25"));
    assert_eq!(ledger.view().account().cash_balance, dec("949.75"));
    assert_eq!(ledger.view().account().realized_pnl, dec("-0.25"));

    // Duplicate fee ignored with zero mutation
    let dup_fee = ledger
        .apply(LedgerAction::ApplyFee {
            order_id: OrderId("o1".into()),
            fee_id: "evt-1".into(),
            amount: dec("0.25"),
            timestamp_us: 33,
        })
        .unwrap();
    assert_eq!(
        dup_fee,
        LedgerTransition::DuplicateIgnored {
            sequence: 4,
            order_id: OrderId("o1".into()),
            event_id: "evt-1".into(),
        }
    );
    assert_eq!(ledger.view().total_fees(), dec("0.25"));

    // Fail-closed: empty fill_id, unknown order_id, overfill, negative fee
    let cash_before = ledger.view().account().cash_balance;
    let pos_before = ledger.view().positions().to_vec();
    let open_before = ledger.view().open_orders().to_vec();

    for bad_action in [
        LedgerAction::ApplyFill {
            order_id: OrderId("o1".into()),
            fill_id: "   ".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.1")),
            timestamp_us: 40,
        },
        LedgerAction::ApplyFill {
            order_id: OrderId("unknown-ord".into()),
            fill_id: "f-unknown".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.1")),
            timestamp_us: 41,
        },
        LedgerAction::ApplyFill {
            order_id: OrderId("o1".into()),
            fill_id: "f-overfill".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.6")),
            timestamp_us: 42,
        },
        LedgerAction::ApplyFee {
            order_id: OrderId("o1".into()),
            fee_id: "".into(),
            amount: dec("1"),
            timestamp_us: 43,
        },
        LedgerAction::ApplyFee {
            order_id: OrderId("unknown-ord".into()),
            fee_id: "fee-unknown".into(),
            amount: dec("1"),
            timestamp_us: 44,
        },
        LedgerAction::ApplyFee {
            order_id: OrderId("o1".into()),
            fee_id: "fee-neg".into(),
            amount: dec("-1"),
            timestamp_us: 45,
        },
    ] {
        let err = ledger.apply(bad_action).unwrap_err();
        assert!(matches!(err, LedgerError::ReconciliationRequired { .. }));
        assert!(ledger.view().reconciliation().recovery_required);
        assert_eq!(ledger.sequence(), 4);
        assert_eq!(ledger.view().account().cash_balance, cash_before);
        assert_eq!(ledger.view().positions(), pos_before.as_slice());
        assert_eq!(ledger.view().open_orders(), open_before.as_slice());
    }
    assert_eq!(ledger.reconciliation_exceptions().len(), 6);
    assert_eq!(ledger.view().reconciliation().exception_count, 6);
}

#[test]
fn cancel_reject_readback_pinning_and_terminal_pruning() {
    let mut ledger = AccountLedger::with_cash_balance(dec("50000"));

    // UnsubmittedIntent rejection releases PendingNew immediately
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "unsent-1",
                "BTCUSDT",
                Side::Buy,
                "0.1",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);
    ledger
        .apply(LedgerAction::RejectOrder {
            order_id: OrderId("unsent-1".into()),
            origin: RejectionOrigin::UnsubmittedIntent,
            reason: "queue full".into(),
            final_venue_proof: false,
            timestamp_us: 20,
        })
        .unwrap();
    assert!(ledger.view().open_orders().is_empty());
    assert!(ledger.view().pending_risk_exposures().is_empty());

    // Final-proof cancel releases immediately
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c-final",
                "BTCUSDT",
                Side::Buy,
                "0.1",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 30,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("c-final", "o-final"),
            "BTCUSDT",
            Side::Buy,
            "0.1",
            Some("50000"),
            true,
            40,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::RequestCancel {
            order_id: OrderId("o-final".into()),
            timestamp_us: 50,
        })
        .unwrap();
    assert_eq!(
        ledger.view().open_order_by_client("c-final").unwrap().state,
        LedgerOrderState::CancelPending
    );
    assert!(ledger.view().pending_risk_exposures()[0].cancel_requested);

    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("o-final".into()),
            final_venue_proof: true,
            timestamp_us: 60,
        })
        .unwrap();
    assert!(ledger.view().open_orders().is_empty());
    assert!(ledger.view().pending_risk_exposures().is_empty());

    // Unproven cancel pins awaiting_final_readback = true and retains conservative exposure
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c-pinned",
                "BTCUSDT",
                Side::Buy,
                "0.2",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 70,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("c-pinned", "o-pinned"),
            "BTCUSDT",
            Side::Buy,
            "0.2",
            Some("50000"),
            true,
            80,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("o-pinned".into()),
            final_venue_proof: false,
            timestamp_us: 90,
        })
        .unwrap();
    assert!(ledger.view().open_orders().is_empty());
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);
    assert_eq!(
        ledger.view().pending_risk_exposures()[0].quantity.0,
        dec("0.2")
    );
    assert!(
        ledger
            .order_by_client("c-pinned")
            .unwrap()
            .reservation
            .awaiting_final_readback
    );

    // Add one more terminal order, then prune down to 1 -> MUST NOT evict c-pinned!
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "c-extra",
                "BTCUSDT",
                Side::Buy,
                "0.1",
                "50000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 100,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::RejectOrder {
            order_id: OrderId("c-extra".into()),
            origin: RejectionOrigin::UnsubmittedIntent,
            reason: "local reject".into(),
            final_venue_proof: false,
            timestamp_us: 110,
        })
        .unwrap();
    assert_eq!(ledger.terminal_order_count(), 4);

    let pruned = ledger.prune_terminal_orders(1);
    assert_eq!(pruned, vec!["unsent-1", "c-final", "c-extra"]);
    assert_eq!(ledger.terminal_order_count(), 1);
    assert!(ledger.order_by_client("c-pinned").is_some());
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);

    // Reconcile while exchange still shows o-pinned -> mismatch recorded, stays pinned!
    let rec_still_open = ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![OpenOrder {
                order_id: OrderId("o-pinned".into()),
                client_order_id: Some("c-pinned".into()),
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                order_type: OrderType::Limit,
                original_quantity: Quantity(dec("0.2")),
                remaining_quantity: Quantity(dec("0.2")),
                filled_quantity: Quantity::zero(),
                price: Some(Price(dec("50000"))),
                status: OrderStatus::Accepted,
                created_at: 80,
                updated_at: 95,
            }],
            exchange_positions: Some(vec![]),
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: 120,
        })
        .unwrap();
    assert!(matches!(
        rec_still_open,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::Reconciled {
                exchange_reconciled: false,
                mismatch_count: 1,
                released_readback_count: 0,
            },
            ..
        }
    ));
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);

    // Reconcile when exchange proves o-pinned is absent -> releases reservation & reconciles cleanly!
    let rec_clean = ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![],
            exchange_positions: Some(vec![]),
            exchange_cash_balance: Some(dec("50000")),
            exchange_account_readback: None,
            reconciled_at_us: 130,
        })
        .unwrap();
    assert!(matches!(
        rec_clean,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::Reconciled {
                exchange_reconciled: true,
                mismatch_count: 0,
                released_readback_count: 1,
            },
            ..
        }
    ));
    assert!(ledger.view().pending_risk_exposures().is_empty());
    assert!(ledger.view().reconciliation().exchange_reconciled);
    assert_eq!(ledger.view().reconciliation().last_reconciled_at_us, 130);

    // Now pruning to 0 cleanly evicts c-pinned!
    let pruned_after = ledger.prune_terminal_orders(0);
    assert_eq!(pruned_after, vec!["c-pinned"]);
    assert_eq!(ledger.terminal_order_count(), 0);
}

#[test]
fn modify_order_enforces_notional_and_price_bounds_and_increments_revision() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "m1",
                "SOLUSDT",
                Side::Buy,
                "10",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("m1", "om1"),
            "SOLUSDT",
            Side::Buy,
            "10",
            Some("100"),
            true,
            20,
        ))
        .unwrap();

    // Illegal Buy price increase above execution_price_bound (101 > 100) rejected
    let seq_before = ledger.sequence();
    assert!(matches!(
        ledger.apply(LedgerAction::ModifyOrder {
            order_id: OrderId("om1".into()),
            new_quantity: None,
            new_price: Some(Price(dec("101"))),
            timestamp_us: 25,
        }),
        Err(LedgerError::InvalidModification { .. })
    ));
    assert_eq!(ledger.sequence(), seq_before);

    // Illegal quantity/notional increase (11 * 100 > 10 * 100) rejected
    assert!(matches!(
        ledger.apply(LedgerAction::ModifyOrder {
            order_id: OrderId("om1".into()),
            new_quantity: Some(Quantity(dec("11"))),
            new_price: None,
            timestamp_us: 26,
        }),
        Err(LedgerError::InvalidModification { .. })
    ));
    assert_eq!(ledger.sequence(), seq_before);

    // Legal price improvement + qty shrink commits and increments revision
    let m_ok = ledger
        .apply(LedgerAction::ModifyOrder {
            order_id: OrderId("om1".into()),
            new_quantity: Some(Quantity(dec("6"))),
            new_price: Some(Price(dec("95"))),
            timestamp_us: 30,
        })
        .unwrap();
    assert!(matches!(
        m_ok,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::OrderModified {
                revision: 1,
                state: LedgerOrderState::Accepted,
                ..
            },
            ..
        }
    ));
    let ord = ledger.view().open_order(&OrderId("om1".into())).unwrap();
    assert_eq!(ord.revision, 1);
    assert_eq!(ord.original_qty.0, dec("6"));
    assert_eq!(ord.limit_price, Some(Price(dec("95"))));
    // Conservative observed_unit_price stays at 100 -> exposure notional = 6 * 100 = 600
    assert_eq!(
        ledger.view().pending_risk_exposures()[0].notional,
        dec("600")
    );
}

#[test]
fn mark_prices_drawdown_market_order_and_venue_history_and_readback_scope() {
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:paper-bybit"),
        VenueId::BYBIT_LINEAR,
        dec("1000"),
        500,
    );

    // Market order requires price_reference + max_slippage_bps
    let mut bad_mkt = market_envelope("bad-m", "BTCUSDT", Side::Buy, "1", "100", 50, false);
    bad_mkt.price_reference = None;
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: bad_mkt,
            timestamp_us: 600,
        }),
        Err(LedgerError::InvalidOrderIntent(_))
    ));

    // Valid market order with 100 bps slippage around 100 -> unit_price = 101
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: market_envelope("mkt-1", "BTCUSDT", Side::Buy, "2", "100", 100, false),
            timestamp_us: 700,
        })
        .unwrap();
    assert_eq!(
        ledger.view().pending_risk_exposures()[0].notional,
        dec("202")
    );

    // Ack payload mismatch rejected with zero mutation
    let seq = ledger.sequence();
    assert!(matches!(
        ledger.apply(ack_action(
            ("mkt-1", "omkt-1"),
            "ETHUSDT",
            Side::Buy,
            "2",
            None,
            true,
            710,
        )),
        Err(LedgerError::AckPayloadMismatch { .. })
    ));
    assert_eq!(ledger.sequence(), seq);

    // Bind, replace venue_order_id, fill
    ledger
        .apply(ack_action(
            ("mkt-1", "omkt-1"),
            "BTCUSDT",
            Side::Buy,
            "2",
            None,
            true,
            720,
        ))
        .unwrap();
    ledger
        .replace_venue_order_id(&OrderId("omkt-1".into()), "venue-v2".to_string())
        .unwrap();
    let rec = ledger.order_by_id(&OrderId("omkt-1".into())).unwrap();
    assert_eq!(rec.venue_order_id.as_deref(), Some("venue-v2"));
    assert_eq!(rec.venue_order_history, vec!["omkt-1".to_string()]);

    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("omkt-1".into()),
            fill_id: "fm-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("2")),
            timestamp_us: 730,
        })
        .unwrap();

    // Mark price up to 150 -> equity = 800 + 200 + 100 = 1100 (new HWM = 1100, dd = 0%)
    let mut marks = HashMap::new();
    marks.insert(Symbol::new("BTCUSDT"), Price(dec("150")));
    ledger
        .apply(LedgerAction::MarkPrices {
            prices: marks,
            timestamp_us: 800,
        })
        .unwrap();
    assert_eq!(ledger.view().equity(), dec("1100"));
    assert_eq!(ledger.view().account().high_water_mark, dec("1100"));
    assert!((ledger.view().account().drawdown_pct - 0.0).abs() < 1e-12);

    // Mark price down to 95 -> equity = 800 + 200 - 10 = 990 (dd = 110/1100 * 100 = 10%)
    let mut marks_down = HashMap::new();
    marks_down.insert(Symbol::new("BTCUSDT"), Price(dec("95")));
    ledger
        .apply(LedgerAction::MarkPrices {
            prices: marks_down,
            timestamp_us: 900,
        })
        .unwrap();
    assert_eq!(ledger.view().equity(), dec("990"));
    assert!((ledger.view().account().drawdown_pct - 10.0).abs() < 1e-9);
    assert!((ledger.view().account().max_drawdown_pct - 10.0).abs() < 1e-9);

    // Non-positive mark price rejected with zero mutation
    let mut bad_marks = HashMap::new();
    bad_marks.insert(Symbol::new("BTCUSDT"), Price(Decimal::ZERO));
    let seq_before_bad = ledger.sequence();
    assert!(matches!(
        ledger.apply(LedgerAction::MarkPrices {
            prices: bad_marks,
            timestamp_us: 950,
        }),
        Err(LedgerError::InvalidMarkPrice { .. })
    ));
    assert_eq!(ledger.sequence(), seq_before_bad);

    // Account readback with mismatched account_id rejected with zero mutation
    let wrong_readback = AccountView {
        account_id: Some(AccountId::from("acct:other")),
        ..AccountView::default()
    };
    assert!(matches!(
        ledger.apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: Some(wrong_readback),
            reconciled_at_us: 1_000,
        }),
        Err(LedgerError::InvalidReconciliationSnapshot(_))
    ));
    assert_eq!(ledger.sequence(), seq_before_bad);

    // Valid account readback with zero-qty position strips phantom position cleanly
    let mut clean_readback = AccountView {
        account_id: Some(AccountId::from("acct:paper-bybit")),
        cash_balance: dec("1050"),
        ..AccountView::default()
    };
    clean_readback.positions.insert(
        Symbol::new("ETHUSDT"),
        Position {
            symbol: Symbol::new("ETHUSDT"),
            quantity: Quantity::zero(),
            avg_price: Price::zero(),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        },
    );
    ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: Some(clean_readback),
            reconciled_at_us: 1_010,
        })
        .unwrap();
    assert!(ledger.view().positions().is_empty());
    assert_eq!(ledger.view().account().cash_balance, dec("1050"));
}

#[test]
fn notional_contract_venue_reject_query_helpers_and_json_roundtrip() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));

    // 1. Notional fill contract on non-reduce BUY order allows extra shares on price improvement
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "nc-1",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("nc-1", "onc-1"),
            "BTCUSDT",
            Side::Buy,
            "1",
            Some("100"),
            true,
            20,
        ))
        .unwrap();
    ledger
        .register_notional_fill_contract(&OrderId("onc-1".into()), Price(dec("100")))
        .unwrap();

    // Fill 1.25 shares @ 80 = 100 notional (price improved < 100, exact notional <= 100) -> ALLOWED!
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("onc-1".into()),
            fill_id: "fnc-1".into(),
            price: Price(dec("80")),
            quantity: Quantity(dec("1.25")),
            timestamp_us: 30,
        })
        .unwrap();
    assert_eq!(
        ledger
            .view()
            .position(&Symbol::new("BTCUSDT"))
            .unwrap()
            .quantity,
        dec("1.25")
    );
    assert!(ledger.view().open_orders().is_empty());

    // 2. VenueReport rejection without final proof pins readback until ReconcileSnapshot
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "vr-1",
                "ETHUSDT",
                Side::Buy,
                "1",
                "3000",
                TimeInForce::GTC,
                false,
            ),
            timestamp_us: 40,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("vr-1", "ovr-1"),
            "ETHUSDT",
            Side::Buy,
            "1",
            Some("3000"),
            true,
            50,
        ))
        .unwrap();

    // Verify zero-allocation query helpers on LedgerView
    assert_eq!(
        ledger.view().open_orders_for_strategy("strat-gbdt").count(),
        1
    );
    assert_eq!(ledger.view().open_orders_for_strategy("other").count(), 0);
    assert_eq!(
        ledger
            .view()
            .open_orders_for_symbol(&Symbol::new("ETHUSDT"))
            .count(),
        1
    );
    assert!(ledger
        .view()
        .has_open_order_for_symbol(&Symbol::new("ETHUSDT")));
    assert!(!ledger
        .view()
        .has_open_order_for_symbol(&Symbol::new("BTCUSDT")));

    // JSON round-trip of LedgerView and AccountLedgerProjectionInput
    let proj_input = ledger.view().projection_input();
    let proj_json = serde_json::to_string(&proj_input).expect("serialize projection input");
    let proj_back: account_ledger::AccountLedgerProjectionInput =
        serde_json::from_str(&proj_json).expect("deserialize projection input");
    assert_eq!(proj_back, proj_input);

    ledger
        .apply(LedgerAction::RejectOrder {
            order_id: OrderId("ovr-1".into()),
            origin: RejectionOrigin::VenueReport,
            reason: "post-only crossed".into(),
            final_venue_proof: false,
            timestamp_us: 60,
        })
        .unwrap();
    assert!(ledger.view().open_orders().is_empty());
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);

    ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: 70,
        })
        .unwrap();
    assert!(ledger.view().pending_risk_exposures().is_empty());
    assert!(ledger.view().reconciliation().exchange_reconciled);
}

#[test]
fn late_fill_on_canceled_order_pruned_dup_idempotency_and_reconcile_mismatches() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));

    // 1. Late fill racing an unproven cancel accounts fill without resurrecting terminal state
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: limit_envelope(
                "race-1",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::IOC,
                false,
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(ack_action(
            ("race-1", "orace-1"),
            "BTCUSDT",
            Side::Buy,
            "1",
            Some("100"),
            true,
            20,
        ))
        .unwrap();
    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("orace-1".into()),
            final_venue_proof: false,
            timestamp_us: 30,
        })
        .unwrap();
    assert_eq!(
        ledger.order_by_client("race-1").unwrap().state,
        LedgerOrderState::Canceled
    );
    assert_eq!(ledger.view().pending_risk_exposures().len(), 1);

    // Late full fill consumes entire order -> keeps state Canceled (no resurrection) AND clears readback!
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("orace-1".into()),
            fill_id: "late-fill-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 40,
        })
        .unwrap();
    assert_eq!(
        ledger.order_by_client("race-1").unwrap().state,
        LedgerOrderState::Canceled
    );
    assert!(
        !ledger
            .order_by_client("race-1")
            .unwrap()
            .reservation
            .awaiting_final_readback
    );
    assert!(ledger.view().open_orders().is_empty());
    assert!(ledger.view().pending_risk_exposures().is_empty());
    assert_eq!(
        ledger
            .view()
            .position(&Symbol::new("BTCUSDT"))
            .unwrap()
            .quantity,
        dec("1")
    );

    // 2. Prune terminal order, then replay same fill_id -> still DuplicateIgnored (never recovery_required!)
    let pruned = ledger.prune_terminal_orders(0);
    assert_eq!(pruned, vec!["race-1"]);
    let dup = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("orace-1".into()),
            fill_id: "late-fill-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 50,
        })
        .unwrap();
    assert!(matches!(dup, LedgerTransition::DuplicateIgnored { .. }));
    assert!(!ledger.view().reconciliation().recovery_required);

    // 3. ReconcileSnapshot detects exchange-only open order + exchange position mismatch
    let rec = ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![OpenOrder {
                order_id: OrderId("ex-ghost".into()),
                client_order_id: None,
                symbol: Symbol::new("SOLUSDT"),
                side: Side::Buy,
                order_type: OrderType::Limit,
                original_quantity: Quantity(dec("2")),
                remaining_quantity: Quantity(dec("2")),
                filled_quantity: Quantity::zero(),
                price: Some(Price(dec("200"))),
                status: OrderStatus::Accepted,
                created_at: 55,
                updated_at: 55,
            }],
            exchange_positions: Some(vec![
                Position {
                    symbol: Symbol::new("BTCUSDT"),
                    quantity: Quantity(dec("1.5")),
                    avg_price: Price(dec("100")),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
                Position {
                    symbol: Symbol::new("ETHUSDT"),
                    quantity: Quantity(dec("0.5")),
                    avg_price: Price(dec("3000")),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
            ]),
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: 60,
        })
        .unwrap();
    assert!(matches!(
        rec,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::Reconciled {
                exchange_reconciled: false,
                mismatch_count: 3, // 1 exchange-only order + 1 BTC qty mismatch + 1 ETH exchange-only pos
                released_readback_count: 0,
            },
            ..
        }
    ));
    assert!(!ledger.view().reconciliation().exchange_reconciled);
    assert_eq!(ledger.view().reconciliation().mismatch_count, 3);
}
