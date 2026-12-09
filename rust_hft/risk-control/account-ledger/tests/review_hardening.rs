//! Regression and hardening tests covering PR #1506 review findings:
//! 1. Account/venue scope enforcement on `SubmitOrder` and `AckOrder` (including unset envelopes)
//! 2. Exchange reconciliation comparison of `symbol`, `side`, `order_type`, and `price`
//! 3. `register_notional_fill_contract` overwrite and mid-fill reset prevention
//! 4. Checked `Decimal` overflow handling in `MarkPrices` with zero partial mutation
//! 5. Canonical `LedgerView::state_digest()` collision resistance across side, price, tif, and exposures

use account_ledger::{
    AccountLedger, LedgerAction, LedgerError, LedgerTransition, LedgerTransitionKind,
};
use hft_core::{
    AccountId, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use ports::{
    OpenOrder, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle, OrderIntentSpec, OrderStatus,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn make_limit_envelope(
    cid: &str,
    symbol: &str,
    side: Side,
    qty: &str,
    price: &str,
    tif: TimeInForce,
    scope: (Option<&str>, Option<VenueId>),
) -> OrderIntentEnvelope {
    let (account, venue) = scope;
    let mut env = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Limit,
                price: Some(Price(dec(price))),
                time_in_force: tif,
                strategy_id: "strat-hardening".to_string(),
            },
            venue,
        ),
        OrderIntentLifecycle::new(1_000, 10_000_000),
    )
    .with_client_order_id(cid);
    if let Some(acct) = account {
        env = env.with_account_id(AccountId::from(acct));
    }
    env
}

#[test]
fn submit_and_ack_enforce_ledger_account_and_venue_scope() {
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:A"),
        VenueId::BYBIT_LINEAR,
        dec("10000"),
        1_000,
    );

    // 1. Cross-account SubmitOrder rejected with zero state mutation
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-foreign-acct",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                (Some("acct:B"), Some(VenueId::BYBIT_LINEAR)),
            ),
            timestamp_us: 2_000,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::InvalidOrderIntent(_)));
    assert_eq!(ledger.sequence(), 0);
    assert!(ledger.view().open_orders().is_empty());

    // 2. Cross-venue SubmitOrder rejected with zero state mutation
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-foreign-venue",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                (Some("acct:A"), Some(VenueId::BINANCE_FUTURES)),
            ),
            timestamp_us: 2_100,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::InvalidOrderIntent(_)));
    assert_eq!(ledger.sequence(), 0);
    assert!(ledger.view().open_orders().is_empty());

    // 3. Unset/default envelope identity cannot be bound to a foreign account or venue on AckOrder
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-unset",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 2_200,
        })
        .unwrap();
    assert_eq!(ledger.sequence(), 1);

    let err_acct = ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-foreign-acct".into()),
            client_order_id: Some("cid-unset".into()),
            account_id: Some(AccountId::from("acct:B")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 2_300,
        })
        .unwrap_err();
    assert!(matches!(err_acct, LedgerError::AckPayloadMismatch { .. }));
    assert_eq!(ledger.sequence(), 1);
    assert!(ledger
        .order_by_id(&OrderId("ord-foreign-acct".into()))
        .is_none());

    let err_venue = ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-foreign-venue".into()),
            client_order_id: Some("cid-unset".into()),
            account_id: Some(AccountId::from("acct:A")),
            venue: Some(VenueId::BINANCE_FUTURES),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 2_400,
        })
        .unwrap_err();
    assert!(matches!(err_venue, LedgerError::AckPayloadMismatch { .. }));
    assert_eq!(ledger.sequence(), 1);
    assert!(ledger
        .order_by_id(&OrderId("ord-foreign-venue".into()))
        .is_none());

    // 4. Matching account & venue scope succeeds
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-ok".into()),
            client_order_id: Some("cid-unset".into()),
            account_id: Some(AccountId::from("acct:A")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 2_500,
        })
        .unwrap();
    assert_eq!(ledger.sequence(), 2);
    let bound = ledger.order_by_id(&OrderId("ord-ok".into())).unwrap();
    assert_eq!(bound.account_id, Some(AccountId::from("acct:A")));
    assert_eq!(bound.venue, Some(VenueId::BYBIT_LINEAR));
}

#[test]
fn reconcile_detects_symbol_side_and_price_mismatches_on_matched_orders() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-rec",
                "BTCUSDT",
                Side::Buy,
                "1",
                "50000",
                TimeInForce::GTC,
                (None, Some(VenueId::BYBIT_LINEAR)),
            ),
            timestamp_us: 100,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-rec".into()),
            client_order_id: Some("cid-rec".into()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("50000"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 110,
        })
        .unwrap();

    // Latch recovery_required = true via unknown order fill
    assert!(ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-unknown".into()),
            fill_id: "f-unk".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 120,
        })
        .is_err());
    assert!(ledger.view().reconciliation().recovery_required);

    let base_ex_order = OpenOrder {
        order_id: OrderId("ord-rec".into()),
        client_order_id: Some("cid-rec".into()),
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        original_quantity: Quantity(dec("1")),
        remaining_quantity: Quantity(dec("1")),
        filled_quantity: Quantity::zero(),
        price: Some(Price(dec("50000"))),
        status: OrderStatus::Accepted,
        created_at: 110,
        updated_at: 130,
    };

    // Wrong symbol, wrong side, wrong price, missing price -> each MUST fail reconciliation
    let mut bad_symbol = base_ex_order.clone();
    bad_symbol.symbol = Symbol::new("ETHUSDT");

    let mut bad_side = base_ex_order.clone();
    bad_side.side = Side::Sell;

    let mut bad_price = base_ex_order.clone();
    bad_price.price = Some(Price(dec("51000")));

    let mut missing_price = base_ex_order.clone();
    missing_price.price = None;

    for (idx, mismatch_order) in [bad_symbol, bad_side, bad_price, missing_price]
        .into_iter()
        .enumerate()
    {
        let tx = ledger
            .apply(LedgerAction::ReconcileSnapshot {
                exchange_orders: vec![mismatch_order],
                exchange_positions: None,
                exchange_cash_balance: None,
                exchange_account_readback: None,
                reconciled_at_us: 200 + idx as u64,
            })
            .unwrap();
        assert!(matches!(
            tx,
            LedgerTransition::Committed {
                kind: LedgerTransitionKind::Reconciled {
                    exchange_reconciled: false,
                    mismatch_count: 1,
                    released_readback_count: 0,
                },
                ..
            }
        ));
        assert!(!ledger.view().reconciliation().exchange_reconciled);
        assert!(ledger.view().reconciliation().recovery_required);
    }

    // Exact match reconciles cleanly and clears recovery_required
    let ok = ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![base_ex_order],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: 300,
        })
        .unwrap();
    assert!(matches!(
        ok,
        LedgerTransition::Committed {
            kind: LedgerTransitionKind::Reconciled {
                exchange_reconciled: true,
                mismatch_count: 0,
                released_readback_count: 0,
            },
            ..
        }
    ));
    assert!(ledger.view().reconciliation().exchange_reconciled);
    assert!(!ledger.view().reconciliation().recovery_required);
}

#[test]
fn register_notional_fill_contract_rejects_overwrite_and_mid_fill_reset() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-nc",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 10,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-nc".into()),
            client_order_id: Some("cid-nc".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 20,
        })
        .unwrap();

    // First registration succeeds; identical repeat before fills is idempotent
    ledger
        .register_notional_fill_contract(&OrderId("ord-nc".into()), Price(dec("100")))
        .unwrap();
    ledger
        .register_notional_fill_contract(&OrderId("ord-nc".into()), Price(dec("100")))
        .unwrap();
    // Overwriting with a different price is rejected
    assert!(matches!(
        ledger.register_notional_fill_contract(&OrderId("ord-nc".into()), Price(dec("99"))),
        Err(LedgerError::InvalidOrderIntent(_))
    ));

    // Partial fill: 0.5 @ 100 = 50 notional consumed
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-nc".into()),
            fill_id: "fill-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 30,
        })
        .unwrap();

    // Re-registering mid-fill MUST be rejected and MUST NOT zero out filled_notional!
    assert!(matches!(
        ledger.register_notional_fill_contract(&OrderId("ord-nc".into()), Price(dec("100"))),
        Err(LedgerError::InvalidOrderIntent(_))
    ));

    // Second fill: 0.75 @ 80 = 60 notional -> 50 + 60 = 110 > 100 MUST be rejected!
    assert!(matches!(
        ledger.apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-nc".into()),
            fill_id: "fill-2".into(),
            price: Price(dec("80")),
            quantity: Quantity(dec("0.75")),
            timestamp_us: 40,
        }),
        Err(LedgerError::ReconciliationRequired { .. })
    ));

    // A separate partially-filled order without a prior contract also rejects first-time registration
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-nc2",
                "ETHUSDT",
                Side::Buy,
                "2",
                "100",
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 50,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-nc2".into()),
            client_order_id: Some("cid-nc2".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("2")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 60,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-nc2".into()),
            fill_id: "fill-nc2-1".into(),
            price: Price(dec("100")),
            quantity: Quantity(dec("1")),
            timestamp_us: 70,
        })
        .unwrap();
    assert!(matches!(
        ledger.register_notional_fill_contract(&OrderId("ord-nc2".into()), Price(dec("100"))),
        Err(LedgerError::InvalidOrderIntent(_))
    ));
}

#[test]
fn mark_prices_decimal_max_overflow_returns_err_with_zero_partial_mutation() {
    let mut ledger = AccountLedger::with_cash_balance(dec("1000"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "cid-ovf",
                "BTCUSDT",
                Side::Buy,
                "2",
                "1",
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 100,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-ovf".into()),
            client_order_id: Some("cid-ovf".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("2")),
            requested_price: Some(Price(dec("1"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 110,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-ovf".into()),
            fill_id: "f-ovf".into(),
            price: Price(dec("1")),
            quantity: Quantity(dec("2")),
            timestamp_us: 120,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::MarkPrices {
            prices: HashMap::from([(Symbol::new("BTCUSDT"), Price(dec("2")))]),
            timestamp_us: 150,
        })
        .unwrap();

    let seq_before = ledger.sequence();
    let digest_before = ledger.view().state_digest();
    let pos_before = ledger
        .view()
        .position(&Symbol::new("BTCUSDT"))
        .unwrap()
        .clone();
    let equity_before = ledger.view().equity();
    assert_eq!(pos_before.updated_at_us, 150);
    assert_eq!(pos_before.unrealized_pnl, dec("2"));

    // Decimal::MAX mark price on qty=2 MUST return Err(ArithmeticOverflow) with zero mutation
    let err = ledger
        .apply(LedgerAction::MarkPrices {
            prices: HashMap::from([(Symbol::new("BTCUSDT"), Price(Decimal::MAX))]),
            timestamp_us: 999,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::ArithmeticOverflow(_)));
    assert_eq!(ledger.sequence(), seq_before);
    assert_eq!(ledger.view().state_digest(), digest_before);
    assert_eq!(ledger.view().equity(), equity_before);
    assert_eq!(
        ledger.view().position(&Symbol::new("BTCUSDT")).unwrap(),
        &pos_before
    );

    // Subsequent valid MarkPrices works cleanly, proving market_prices was not polluted
    ledger
        .apply(LedgerAction::MarkPrices {
            prices: HashMap::from([(Symbol::new("BTCUSDT"), Price(dec("3")))]),
            timestamp_us: 1_000,
        })
        .unwrap();
    assert_eq!(
        ledger
            .view()
            .position(&Symbol::new("BTCUSDT"))
            .unwrap()
            .unrealized_pnl,
        dec("4")
    );
    assert_eq!(
        ledger
            .view()
            .position(&Symbol::new("BTCUSDT"))
            .unwrap()
            .updated_at_us,
        1_000
    );
}

#[test]
fn state_digest_distinguishes_order_side_limit_price_tif_and_pending_exposures() {
    let submit_one = |side: Side, price: &str, tif: TimeInForce| -> AccountLedger {
        let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
        ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: make_limit_envelope(
                    "cid-same",
                    "BTCUSDT",
                    side,
                    "1",
                    price,
                    tif,
                    (None, None),
                ),
                timestamp_us: 100,
            })
            .unwrap();
        ledger
    };

    let buy_100 = submit_one(Side::Buy, "100", TimeInForce::GTC);
    let buy_100_clone = submit_one(Side::Buy, "100", TimeInForce::GTC);
    let sell_100 = submit_one(Side::Sell, "100", TimeInForce::GTC);
    let buy_101 = submit_one(Side::Buy, "101", TimeInForce::GTC);
    let buy_100_post_only = submit_one(Side::Buy, "100", TimeInForce::PostOnly);

    // Determinism
    assert_eq!(
        buy_100.view().state_digest(),
        buy_100_clone.view().state_digest()
    );
    // Negative collision checks: side, limit price, and TIF MUST produce distinct digests
    assert_ne!(
        buy_100.view().state_digest(),
        sell_100.view().state_digest(),
        "Buy vs Sell must not collide in state_digest()"
    );
    assert_ne!(
        buy_100.view().state_digest(),
        buy_101.view().state_digest(),
        "Different limit prices must not collide in state_digest()"
    );
    assert_ne!(
        buy_100.view().state_digest(),
        buy_100_post_only.view().state_digest(),
        "Different TIF / passive flags must not collide in state_digest()"
    );

    // Pending risk exposures (awaiting_final_readback vs released) must produce distinct digests
    let cancel_with_proof = |final_venue_proof: bool| -> AccountLedger {
        let mut ledger = submit_one(Side::Buy, "100", TimeInForce::GTC);
        ledger
            .apply(LedgerAction::AckOrder {
                order_id: OrderId("ord-same".into()),
                client_order_id: Some("cid-same".into()),
                account_id: None,
                venue: None,
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(dec("1")),
                requested_price: Some(Price(dec("100"))),
                strategy_id: "strat-hardening".into(),
                is_venue_ack: true,
                timestamp_us: 110,
            })
            .unwrap();
        ledger
            .apply(LedgerAction::CancelOrder {
                order_id: OrderId("ord-same".into()),
                final_venue_proof,
                timestamp_us: 120,
            })
            .unwrap();
        ledger
    };

    let canceled_released = cancel_with_proof(true);
    let canceled_pinned = cancel_with_proof(false);
    assert!(canceled_released.view().open_orders().is_empty());
    assert!(canceled_pinned.view().open_orders().is_empty());
    assert_eq!(canceled_released.view().pending_risk_exposures().len(), 0);
    assert_eq!(canceled_pinned.view().pending_risk_exposures().len(), 1);
    assert_ne!(
        canceled_released.view().state_digest(),
        canceled_pinned.view().state_digest(),
        "Pending risk exposures must affect state_digest() even when open_orders is empty"
    );
}

fn make_reduce_only_envelope(
    cid: &str,
    symbol: &str,
    side: Side,
    qty: &str,
    price: &str,
) -> OrderIntentEnvelope {
    let mut lifecycle = OrderIntentLifecycle::new(1_000, 10_000_000);
    lifecycle.reduce_only = true;
    OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Limit,
                price: Some(Price(dec(price))),
                time_in_force: TimeInForce::GTC,
                strategy_id: "strat-hardening".to_string(),
            },
            None,
        ),
        lifecycle,
    )
    .with_client_order_id(cid)
}

fn make_market_envelope_with_price(
    cid: &str,
    symbol: &str,
    side: Side,
    qty: &str,
    ref_price: &str,
    intent_price: Option<Price>,
) -> OrderIntentEnvelope {
    let mut lifecycle = OrderIntentLifecycle::new(1_000, 10_000_000);
    lifecycle.max_slippage_bps = Some(100);
    let mut env = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(dec(qty)),
                order_type: OrderType::Market,
                price: intent_price,
                time_in_force: TimeInForce::IOC,
                strategy_id: "strat-hardening".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        lifecycle,
    )
    .with_client_order_id(cid);
    env.price_reference = Some(ports::ExecutionPriceReference {
        venue: VenueId::BYBIT_LINEAR,
        symbol: Symbol::new(symbol),
        side,
        price: Price(dec(ref_price)),
        book_sequence: 1,
        received_at: hft_core::LocalReceiveTimestamp::new(1_000),
    });
    env
}

fn open_long_position(
    ledger: &mut AccountLedger,
    cid: &str,
    oid: &str,
    sym: &str,
    qty: &str,
    px: &str,
) {
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                cid,
                sym,
                Side::Buy,
                qty,
                px,
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 100,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId(oid.into()),
            client_order_id: Some(cid.into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new(sym),
            side: Side::Buy,
            quantity: Quantity(dec(qty)),
            requested_price: Some(Price(dec(px))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 110,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId(oid.into()),
            fill_id: format!("fill-{oid}"),
            price: Price(dec(px)),
            quantity: Quantity(dec(qty)),
            timestamp_us: 120,
        })
        .unwrap();
}

#[test]
fn reduce_only_rejects_overlapping_reservations_partial_fill_race_and_fill_time_flip() {
    let mut ledger = AccountLedger::with_cash_balance(dec("50000"));

    // Repro 1a: +2.0 ETHUSDT long -> simultaneous reduce_only Sell 1.5 + Sell 1.5 rejected on #2
    open_long_position(
        &mut ledger,
        "open-eth",
        "ord-open-eth",
        "ETHUSDT",
        "2",
        "3000",
    );
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-1", "ETHUSDT", Side::Sell, "1.5", "3050"),
            timestamp_us: 200,
        })
        .unwrap();
    let seq_after_ro1 = ledger.sequence();
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-2", "ETHUSDT", Side::Sell, "1.5", "3050"),
            timestamp_us: 210,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::ReduceOnlyRejected { .. }));
    assert_eq!(ledger.sequence(), seq_after_ro1);

    // Remaining headroom is 0.5 -> Sell 0.5 succeeds (1.5 + 0.5 == 2.0)
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-2b", "ETHUSDT", Side::Sell, "0.5", "3050"),
            timestamp_us: 220,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-ro-2b".into()),
            client_order_id: Some("ro-2b".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("0.5")),
            requested_price: Some(Price(dec("3050"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 225,
        })
        .unwrap();

    // Unproven cancel keeps awaiting_final_readback=true -> STILL counts toward reduce_only cap!
    ledger
        .apply(LedgerAction::CancelOrder {
            order_id: OrderId("ord-ro-2b".into()),
            final_venue_proof: false,
            timestamp_us: 230,
        })
        .unwrap();
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-3", "ETHUSDT", Side::Sell, "0.5", "3050"),
            timestamp_us: 240,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // Repro 1b: +2.0 BTCUSDT long -> ro-p1 Sell 2.0 partial fill 0.5 (pos=+1.5, rem=1.5) -> ro-p2 Sell 1.5 rejected
    open_long_position(
        &mut ledger,
        "open-btc",
        "ord-open-btc",
        "BTCUSDT",
        "2",
        "50000",
    );
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-p1", "BTCUSDT", Side::Sell, "2", "50100"),
            timestamp_us: 300,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-ro-p1".into()),
            client_order_id: Some("ro-p1".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("2")),
            requested_price: Some(Price(dec("50100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 310,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-ro-p1".into()),
            fill_id: "f-p1".into(),
            price: Price(dec("50100")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: 320,
        })
        .unwrap();
    assert!(matches!(
        ledger.apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-p2", "BTCUSDT", Side::Sell, "1.5", "50100"),
            timestamp_us: 330,
        }),
        Err(LedgerError::ReduceOnlyRejected { .. })
    ));

    // ModifyOrder on ro-p1 shrinking total qty 2.0 -> 1.5 (remaining 1.0) excludes itself and succeeds
    ledger
        .apply(LedgerAction::ModifyOrder {
            order_id: OrderId("ord-ro-p1".into()),
            new_quantity: Some(Quantity(dec("1.5"))),
            new_price: None,
            timestamp_us: 340,
        })
        .unwrap();
    // Now 0.5 headroom exists on BTCUSDT (pos=1.5, ro-p1 rem=1.0)
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-p3", "BTCUSDT", Side::Sell, "0.5", "50100"),
            timestamp_us: 350,
        })
        .unwrap();

    // Fill-time reduce_only flip guard: regular order reduces SOLUSDT +2.0 -> +0.5 while ro-sol Sell 2.0 rests
    open_long_position(
        &mut ledger,
        "open-sol",
        "ord-open-sol",
        "SOLUSDT",
        "2",
        "100",
    );
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_reduce_only_envelope("ro-sol", "SOLUSDT", Side::Sell, "2", "105"),
            timestamp_us: 400,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-ro-sol".into()),
            client_order_id: Some("ro-sol".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("SOLUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("2")),
            requested_price: Some(Price(dec("105"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 410,
        })
        .unwrap();

    // Regular Sell 1.5 shrinks SOLUSDT long from +2.0 to +0.5
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "reg-sell",
                "SOLUSDT",
                Side::Sell,
                "1.5",
                "105",
                TimeInForce::GTC,
                (None, None),
            ),
            timestamp_us: 420,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-reg-sell".into()),
            client_order_id: Some("reg-sell".into()),
            account_id: None,
            venue: None,
            symbol: Symbol::new("SOLUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("1.5")),
            requested_price: Some(Price(dec("105"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 430,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-reg-sell".into()),
            fill_id: "f-reg".into(),
            price: Price(dec("105")),
            quantity: Quantity(dec("1.5")),
            timestamp_us: 440,
        })
        .unwrap();

    // Now a fill of 2.0 on ro-sol would flip +0.5 -> -1.5 -> MUST fail closed with ReconciliationRequired!
    let seq_before_flip = ledger.sequence();
    let cash_before_flip = ledger.view().account().cash_balance;
    let err = ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("ord-ro-sol".into()),
            fill_id: "f-flip".into(),
            price: Price(dec("105")),
            quantity: Quantity(dec("2")),
            timestamp_us: 450,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::ReconciliationRequired { .. }));
    assert!(ledger.view().reconciliation().recovery_required);
    assert_eq!(ledger.sequence(), seq_before_flip);
    assert_eq!(ledger.view().account().cash_balance, cash_before_flip);
    assert_eq!(
        ledger
            .view()
            .position(&Symbol::new("SOLUSDT"))
            .unwrap()
            .quantity,
        dec("0.5")
    );
}

#[test]
fn market_order_rejects_any_limit_price_including_decimal_max_and_negative() {
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));
    let initial_digest = ledger.view().state_digest();

    for (cid, bad_price) in [
        ("mkt-max", Price(Decimal::MAX)),
        ("mkt-neg", Price(dec("-10"))),
        ("mkt-pos", Price(dec("100"))),
    ] {
        let err = ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: make_market_envelope_with_price(
                    cid,
                    "BTCUSDT",
                    Side::Buy,
                    "2",
                    "100",
                    Some(bad_price),
                ),
                timestamp_us: 1_000,
            })
            .unwrap_err();
        assert!(matches!(err, LedgerError::InvalidOrderIntent(_)));
        assert_eq!(ledger.sequence(), 0);
        assert_eq!(ledger.view().ledger_sequence(), 0);
        assert!(ledger.view().open_orders().is_empty());
        assert!(ledger.order_by_client(cid).is_none());
        assert_eq!(ledger.view().state_digest(), initial_digest);
    }

    // Limit order whose initial quantity * limit_price overflows Decimal also fails closed before mutation
    let mut overflow_limit = make_limit_envelope(
        "lim-overflow",
        "BTCUSDT",
        Side::Buy,
        "2",
        "100",
        TimeInForce::GTC,
        (None, None),
    );
    overflow_limit.intent.price = Some(Price(Decimal::MAX));
    let err = ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: overflow_limit,
            timestamp_us: 1_100,
        })
        .unwrap_err();
    assert!(matches!(err, LedgerError::ArithmeticOverflow(_)));
    assert_eq!(ledger.sequence(), 0);
    assert!(ledger.view().open_orders().is_empty());
    assert!(ledger.order_by_client("lim-overflow").is_none());
    assert_eq!(ledger.view().state_digest(), initial_digest);
}

#[test]
fn register_notional_fill_contract_rejects_market_order_and_out_of_bound_price_keeping_view_synced()
{
    let mut ledger = AccountLedger::with_cash_balance(dec("10000"));

    // 1. Bound Market BUY order (ref=100, slippage=100bps -> bound=101)
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_market_envelope_with_price(
                "mkt-nc",
                "BTCUSDT",
                Side::Buy,
                "1",
                "100",
                None,
            ),
            timestamp_us: 100,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-mkt-nc".into()),
            client_order_id: Some("mkt-nc".into()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: None,
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 110,
        })
        .unwrap();
    assert!(ledger.publish_snapshot_if_dirty());
    assert!(!ledger.publish_snapshot_if_dirty());

    for bad_price in [Price(dec("999999")), Price(dec("100"))] {
        assert!(matches!(
            ledger.register_notional_fill_contract(&OrderId("ord-mkt-nc".into()), bad_price),
            Err(LedgerError::InvalidOrderIntent(_))
        ));
        let rec = ledger.order_by_id(&OrderId("ord-mkt-nc".into())).unwrap();
        let view_ord = ledger
            .view()
            .open_order(&OrderId("ord-mkt-nc".into()))
            .unwrap();
        assert_eq!(rec.limit_price, None);
        assert_eq!(view_ord.limit_price, None);
        assert_eq!(
            ledger.view().pending_risk_exposures()[0].notional,
            dec("101")
        );
        assert!(!ledger.publish_snapshot_if_dirty());
    }

    // 2. Limit BUY order @ 100 rejects out-of-bound price 101 and keeps view synchronized
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: make_limit_envelope(
                "lim-nc",
                "ETHUSDT",
                Side::Buy,
                "1",
                "100",
                TimeInForce::GTC,
                (None, Some(VenueId::BYBIT_LINEAR)),
            ),
            timestamp_us: 200,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("ord-lim-nc".into()),
            client_order_id: Some("lim-nc".into()),
            account_id: None,
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("1")),
            requested_price: Some(Price(dec("100"))),
            strategy_id: "strat-hardening".into(),
            is_venue_ack: true,
            timestamp_us: 210,
        })
        .unwrap();
    assert!(matches!(
        ledger.register_notional_fill_contract(&OrderId("ord-lim-nc".into()), Price(dec("101"))),
        Err(LedgerError::InvalidOrderIntent(_))
    ));
    ledger
        .register_notional_fill_contract(&OrderId("ord-lim-nc".into()), Price(dec("100")))
        .unwrap();
    assert_eq!(
        ledger
            .view()
            .open_order(&OrderId("ord-lim-nc".into()))
            .unwrap()
            .limit_price,
        Some(Price(dec("100")))
    );
}

#[test]
fn reconcile_readback_rejects_non_finite_and_negative_drawdown_metrics() {
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:A"),
        VenueId::BYBIT_LINEAR,
        dec("1000"),
        100,
    );

    let bad_cases = [
        (f64::INFINITY, 0.0),
        (f64::NEG_INFINITY, 0.0),
        (f64::NAN, 0.0),
        (-1.0, 0.0),
        (0.0, f64::INFINITY),
        (0.0, f64::NAN),
        (0.0, -0.5),
    ];

    for (idx, (max_dd, cur_dd)) in bad_cases.into_iter().enumerate() {
        let bad_readback = ports::AccountView {
            account_id: Some(AccountId::from("acct:A")),
            cash_balance: dec("1000"),
            max_drawdown_pct: max_dd,
            drawdown_pct: cur_dd,
            ..ports::AccountView::default()
        };
        let err = ledger
            .apply(LedgerAction::ReconcileSnapshot {
                exchange_orders: vec![],
                exchange_positions: None,
                exchange_cash_balance: None,
                exchange_account_readback: Some(bad_readback),
                reconciled_at_us: 200 + idx as u64,
            })
            .unwrap_err();
        assert!(matches!(err, LedgerError::InvalidReconciliationSnapshot(_)));
        assert_eq!(ledger.sequence(), 0);
        assert_eq!(ledger.view().account().max_drawdown_pct, 0.0);
        assert_eq!(ledger.view().account().drawdown_pct, 0.0);
    }
}
