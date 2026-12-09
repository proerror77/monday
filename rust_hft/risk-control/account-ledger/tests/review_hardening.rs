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
