//! Schema conformance and end-to-end `AccountLedger` -> `AccountLedgerProjectionV1`
//! tests verifying 1:1 fidelity with frozen `monday.account_ledger_projection.v1`.

use account_ledger::{
    AccountLedger, AccountLedgerProjectionInput, LedgerAction, LedgerInstrument, LedgerOrderState,
};
use chrono::{DateTime, Utc};
use hft_core::{
    AccountId, AssetClass, DecimalStep, InstrumentPrecision, LocalReceiveTimestamp, LotQty,
    OrderId, OrderType, Price, ProductType, Quantity, Side, Symbol, TimeInForce, VenueId,
};
use hft_governance_contracts::account_ledger_projection::{
    format_non_negative_decimal, format_signed_decimal, is_valid_non_negative_decimal_str,
    is_valid_signed_decimal_str, timestamp_us_to_utc, AccountLedgerProjectionError,
    AccountLedgerProjectionParams, AccountLedgerProjectionV1, AccountModeV1,
    LedgerOpenOrderProjectionV1, LedgerOpenOrderStateV1, LedgerOrderSideV1, LedgerOrderTypeV1,
    LedgerPositionProjectionV1, LedgerReconciliationProjectionV1, LedgerTimeInForceV1,
    MondayV2RefsV1, ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION,
};
use hft_governance_contracts::runtime_bundle::digest;
use ports::{
    ExecutionPriceReference, OpenOrder, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle,
    OrderIntentSpec, OrderStatus,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid RFC-3339 timestamp")
        .with_timezone(&Utc)
}

fn project_from_input(
    input: AccountLedgerProjectionInput,
    projected_at: DateTime<Utc>,
    account_mode: AccountModeV1,
) -> AccountLedgerProjectionV1 {
    let positions = input
        .positions
        .into_iter()
        .map(|p| {
            LedgerPositionProjectionV1::from_decimals(
                p.symbol,
                p.venue_symbol,
                p.exact_decimal_qty,
                p.vwap_price,
                p.realized_pnl_usd,
                p.unrealized_pnl_usd,
                timestamp_us_to_utc(p.updated_at_us).expect("valid position ts"),
            )
            .expect("valid position projection")
        })
        .collect();

    let open_orders = input
        .open_orders
        .into_iter()
        .map(|o| {
            let state = match o.state {
                LedgerOrderState::PendingNew => LedgerOpenOrderStateV1::PendingNew,
                LedgerOrderState::Accepted => LedgerOpenOrderStateV1::Accepted,
                LedgerOrderState::PartiallyFilled => LedgerOpenOrderStateV1::PartiallyFilled,
                LedgerOrderState::CancelPending | LedgerOrderState::PendingFill => {
                    LedgerOpenOrderStateV1::CancelPending
                }
                terminal => panic!("terminal state {terminal:?} must never appear in open_orders"),
            };
            LedgerOpenOrderProjectionV1 {
                order_id: o.order_id,
                client_order_id: o.client_order_id,
                symbol: o.symbol,
                side: match o.side {
                    Side::Buy => LedgerOrderSideV1::Buy,
                    Side::Sell => LedgerOrderSideV1::Sell,
                },
                order_type: match o.order_type {
                    OrderType::Limit => LedgerOrderTypeV1::Limit,
                    OrderType::Market => LedgerOrderTypeV1::Market,
                },
                tif: match o.tif {
                    TimeInForce::PostOnly => LedgerTimeInForceV1::PostOnly,
                    TimeInForce::GTC => LedgerTimeInForceV1::GTC,
                    TimeInForce::IOC => LedgerTimeInForceV1::IOC,
                    TimeInForce::FOK => LedgerTimeInForceV1::FOK,
                },
                reduce_only: o.reduce_only,
                limit_price: o
                    .limit_price
                    .map(|p| format_non_negative_decimal("limit_price", p).expect("non-neg")),
                original_qty: format_non_negative_decimal("original_qty", o.original_qty)
                    .expect("non-neg"),
                filled_qty: format_non_negative_decimal("filled_qty", o.filled_qty)
                    .expect("non-neg"),
                remaining_qty: format_non_negative_decimal("remaining_qty", o.remaining_qty)
                    .expect("non-neg"),
                state,
            }
        })
        .collect();

    AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at,
        ledger_sequence: input.ledger_sequence,
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        portfolio_id: "pf:paper-strategy-b-gbdt-v2".to_string(),
        account_mode,
        positions,
        open_orders,
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: input.reconciliation.exchange_reconciled,
            mismatch_count: input.reconciliation.mismatch_count,
            last_reconciled_at: timestamp_us_to_utc(input.reconciliation.last_reconciled_at_us)
                .expect("valid reconcile ts"),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "venue:bybit-usdt-perps".to_string(),
            trading_account_ref: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_ref: "sv:strategy-b-gbdt-v2".to_string(),
            portfolio_ref: "pf:paper-strategy-b-gbdt-v2".to_string(),
            latest_snapshot_ref: Some("snap:paper-b-v2-20261209T0405".to_string()),
            latest_receipt_ref: Some("rcpt:exec:dep-001:rev-3:activate".to_string()),
        },
    })
    .expect("valid finalized projection")
}

fn sample_projection() -> AccountLedgerProjectionV1 {
    AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: ts("2026-12-09T04:05:00Z"),
        ledger_sequence: 4207,
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        portfolio_id: "pf:paper-strategy-b-gbdt-v2".to_string(),
        account_mode: AccountModeV1::PaperOnlyZeroRealMoney,
        positions: vec![
            LedgerPositionProjectionV1 {
                symbol: "ETHUSDT".to_string(),
                venue_symbol: "ETHUSDT".to_string(),
                exact_decimal_qty: "-0.500".to_string(),
                vwap_price: "3680.25".to_string(),
                realized_pnl_usd: "-11.00".to_string(),
                unrealized_pnl_usd: "8.75".to_string(),
                updated_at: ts("2026-12-09T04:04:59Z"),
            },
            LedgerPositionProjectionV1 {
                symbol: "BTCUSDT".to_string(),
                venue_symbol: "BTCUSDT".to_string(),
                exact_decimal_qty: "0.015".to_string(),
                vwap_price: "96250.50".to_string(),
                realized_pnl_usd: "42.1850".to_string(),
                unrealized_pnl_usd: "-0.00".to_string(),
                updated_at: ts("2026-12-09T04:04:58.250Z"),
            },
        ],
        open_orders: vec![
            LedgerOpenOrderProjectionV1 {
                order_id: "bybit-paper-ord-9002".to_string(),
                client_order_id: "monday-cli-9002".to_string(),
                symbol: "BTCUSDT".to_string(),
                side: LedgerOrderSideV1::Sell,
                order_type: LedgerOrderTypeV1::Market,
                tif: LedgerTimeInForceV1::IOC,
                reduce_only: true,
                limit_price: None,
                original_qty: "0.015".to_string(),
                filled_qty: "0.00".to_string(),
                remaining_qty: "0.015".to_string(),
                state: LedgerOpenOrderStateV1::PendingNew,
            },
            LedgerOpenOrderProjectionV1 {
                order_id: "bybit-paper-ord-9001".to_string(),
                client_order_id: "monday-cli-9001".to_string(),
                symbol: "SOLUSDT".to_string(),
                side: LedgerOrderSideV1::Buy,
                order_type: LedgerOrderTypeV1::Limit,
                tif: LedgerTimeInForceV1::PostOnly,
                reduce_only: false,
                limit_price: Some("218.450".to_string()),
                original_qty: "2.50".to_string(),
                filled_qty: "0.50".to_string(),
                remaining_qty: "2.0".to_string(),
                state: LedgerOpenOrderStateV1::PartiallyFilled,
            },
        ],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: ts("2026-12-09T04:04:55Z"),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "venue:bybit-usdt-perps".to_string(),
            trading_account_ref: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_ref: "sv:strategy-b-gbdt-v2".to_string(),
            portfolio_ref: "pf:paper-strategy-b-gbdt-v2".to_string(),
            latest_snapshot_ref: Some("snap:paper-b-v2-20261209T0400".to_string()),
            latest_receipt_ref: Some("rcpt:exec:dep-001:rev-3:activate".to_string()),
        },
    })
    .expect("valid sample projection")
}

#[test]
fn projection_normalizes_sorts_validates_and_matches_exact_schema_fields() {
    let proj = sample_projection();
    proj.validate().expect("sample projection validates");
    assert_eq!(
        proj.schema_version,
        ACCOUNT_LEDGER_PROJECTION_SCHEMA_VERSION
    );
    assert!(proj.hot_path_foundry_calls_forbidden);
    assert!(digest(&proj.payload_digest));

    // Deterministic sorting: BTCUSDT before ETHUSDT; monday-cli-9001 before monday-cli-9002
    assert_eq!(proj.positions[0].symbol, "BTCUSDT");
    assert_eq!(proj.positions[1].symbol, "ETHUSDT");
    assert_eq!(proj.positions[0].vwap_price, "96250.5");
    assert_eq!(proj.positions[0].realized_pnl_usd, "42.185");
    assert_eq!(proj.positions[0].unrealized_pnl_usd, "0");
    assert_eq!(proj.positions[1].exact_decimal_qty, "-0.5");
    assert_eq!(proj.positions[1].realized_pnl_usd, "-11");

    assert_eq!(proj.open_orders[0].client_order_id, "monday-cli-9001");
    assert_eq!(proj.open_orders[1].client_order_id, "monday-cli-9002");
    assert_eq!(proj.open_orders[0].limit_price.as_deref(), Some("218.45"));
    assert_eq!(proj.open_orders[0].remaining_qty, "2");
    assert_eq!(proj.open_orders[1].limit_price, None);
    assert_eq!(proj.open_orders[1].filled_qty, "0");

    // Verify exact serialized JSON structure (14 required top-level fields, limit_price: null preserved)
    let val: Value = serde_json::to_value(&proj).expect("to_value");
    let obj = val.as_object().expect("json object");
    assert_eq!(obj.len(), 14);
    assert_eq!(obj["hot_path_foundry_calls_forbidden"], json!(true));
    assert_eq!(
        obj["open_orders"][1]
            .as_object()
            .unwrap()
            .get("limit_price"),
        Some(&Value::Null)
    );

    // Round-trip deserialize & validate
    let roundtrip: AccountLedgerProjectionV1 =
        serde_json::from_value(val).expect("roundtrip deserialize");
    assert_eq!(roundtrip, proj);
    roundtrip.validate().expect("roundtrip validates");

    // Optional nullable monday_v2_refs: omitted on None, accepted as explicit null
    let mut no_opt_refs = proj.clone();
    no_opt_refs.monday_v2_refs.latest_snapshot_ref = None;
    no_opt_refs.monday_v2_refs.latest_receipt_ref = None;
    let no_opt_refs = no_opt_refs.finalize().expect("finalize no_opt_refs");
    let mut no_opt_val = serde_json::to_value(&no_opt_refs).unwrap();
    let refs_obj = no_opt_val["monday_v2_refs"].as_object_mut().unwrap();
    assert!(!refs_obj.contains_key("latest_snapshot_ref"));
    assert!(!refs_obj.contains_key("latest_receipt_ref"));
    refs_obj.insert("latest_snapshot_ref".to_string(), Value::Null);
    refs_obj.insert("latest_receipt_ref".to_string(), Value::Null);
    let from_null: AccountLedgerProjectionV1 = serde_json::from_value(no_opt_val).unwrap();
    from_null
        .validate()
        .expect("explicit null optional refs validate");

    // All 4 account modes and all 4 open-order states round-trip cleanly
    for mode in [
        AccountModeV1::PaperOnlyZeroRealMoney,
        AccountModeV1::Shadow,
        AccountModeV1::LiveSmall,
        AccountModeV1::Live,
    ] {
        let mut p = proj.clone();
        p.account_mode = mode;
        let p = p.finalize().unwrap();
        p.validate().unwrap();
    }
    for state in [
        LedgerOpenOrderStateV1::PendingNew,
        LedgerOpenOrderStateV1::Accepted,
        LedgerOpenOrderStateV1::PartiallyFilled,
        LedgerOpenOrderStateV1::CancelPending,
    ] {
        let mut p = proj.clone();
        p.open_orders[0].state = state;
        let p = p.finalize().unwrap();
        p.validate().unwrap();
    }
}

#[test]
fn decimal_helpers_enforce_exact_regex_and_never_emit_scientific_notation() {
    assert_eq!(format_signed_decimal(Decimal::ZERO), "0");
    assert_eq!(format_signed_decimal(-Decimal::ZERO), "0");
    assert_eq!(format_signed_decimal(Decimal::new(0, 6)), "0");
    assert_eq!(
        format_signed_decimal(Decimal::new(1, 18)),
        "0.000000000000000001"
    );
    assert_eq!(format_signed_decimal(dec("-96250.5000")), "-96250.5");
    assert!(is_valid_non_negative_decimal_str("0"));
    assert!(is_valid_non_negative_decimal_str("0.0000001"));
    assert!(is_valid_non_negative_decimal_str("96250.50"));
    assert!(is_valid_signed_decimal_str("-0.500"));

    for bad in [
        "", "abc", "NaN", "Infinity", "1e-4", "1E+5", "01.5", "00", ".5", "5.", "+1.0", "--1",
        "1.2.3",
    ] {
        assert!(!is_valid_signed_decimal_str(bad), "must reject {bad}");
        assert!(!is_valid_non_negative_decimal_str(bad), "must reject {bad}");
    }
    assert!(!is_valid_non_negative_decimal_str("-0"));
    assert!(!is_valid_non_negative_decimal_str("-0.1"));
}

#[test]
fn rejects_airgap_violation_bad_decimals_tampered_digest_and_unknown_fields() {
    let base = sample_projection();

    // 1. Airgap violation: hot_path_foundry_calls_forbidden = false
    let mut bad_airgap = base.clone();
    bad_airgap.hot_path_foundry_calls_forbidden = false;
    assert_eq!(
        bad_airgap.clone().finalize().unwrap_err(),
        AccountLedgerProjectionError::HotPathFoundryCallsNotForbidden
    );
    assert_eq!(
        bad_airgap.validate().unwrap_err(),
        AccountLedgerProjectionError::HotPathFoundryCallsNotForbidden
    );

    // 2. Invalid schema_version
    let mut bad_schema = base.clone();
    bad_schema.schema_version = "monday.account_ledger_projection.v2".to_string();
    assert!(matches!(
        bad_schema.validate().unwrap_err(),
        AccountLedgerProjectionError::InvalidSchemaVersion(_)
    ));

    // 3. Malformed decimal strings on positions and open_orders
    for bad_qty in ["abc", "NaN", "1e-4", "01.5", ".5", "5.", "+1.0", ""] {
        let mut p = base.clone();
        p.positions[0].exact_decimal_qty = bad_qty.to_string();
        assert!(matches!(
            p.validate().unwrap_err(),
            AccountLedgerProjectionError::InvalidSignedDecimal { .. }
        ));
    }
    let mut neg_vwap = base.clone();
    neg_vwap.positions[0].vwap_price = "-100.00".to_string();
    assert!(matches!(
        neg_vwap.validate().unwrap_err(),
        AccountLedgerProjectionError::InvalidNonNegativeDecimal { .. }
    ));

    let mut neg_rem = base.clone();
    neg_rem.open_orders[0].remaining_qty = "-0.1".to_string();
    assert!(matches!(
        neg_rem.validate().unwrap_err(),
        AccountLedgerProjectionError::InvalidNonNegativeDecimal { .. }
    ));

    // 4. Empty optional ref and oversized symbol/id
    let mut empty_snap = base.clone();
    empty_snap.monday_v2_refs.latest_snapshot_ref = Some("".to_string());
    assert_eq!(
        empty_snap.validate().unwrap_err(),
        AccountLedgerProjectionError::EmptyField("monday_v2_refs.latest_snapshot_ref")
    );
    let mut long_sym = base.clone();
    long_sym.positions[0].symbol = "A".repeat(65);
    assert_eq!(
        long_sym.validate().unwrap_err(),
        AccountLedgerProjectionError::FieldTooLong {
            field: "positions.symbol",
            max: 64
        }
    );

    // 5. Invalid digest format & tampered payload
    for bad_digest in ["bad-sha".to_string(), "A".repeat(64), "z".repeat(64)] {
        let mut tampered = base.clone();
        tampered.payload_digest = bad_digest;
        assert_eq!(
            tampered.validate().unwrap_err(),
            AccountLedgerProjectionError::InvalidPayloadDigest
        );
    }
    let mut tampered_seq = base.clone();
    tampered_seq.ledger_sequence += 1;
    assert_eq!(
        tampered_seq.validate().unwrap_err(),
        AccountLedgerProjectionError::PayloadDigestMismatch
    );

    // 6. Unknown fields & invalid enums rejected at serde deserialization boundary
    let json_val = serde_json::to_value(&base).unwrap();
    let mut extra_top = json_val.clone();
    extra_top
        .as_object_mut()
        .unwrap()
        .insert("unknown_extra".to_string(), json!(1));
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(extra_top).is_err());

    let mut extra_pos = json_val.clone();
    extra_pos["positions"][0]
        .as_object_mut()
        .unwrap()
        .insert("extra_pos_field".to_string(), json!(true));
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(extra_pos).is_err());

    let mut extra_refs = json_val.clone();
    extra_refs["monday_v2_refs"]
        .as_object_mut()
        .unwrap()
        .insert("unknown_ref".to_string(), json!("x"));
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(extra_refs).is_err());

    for bad_state in ["Filled", "Canceled", "Rejected", "Expired", "Open"] {
        let mut bad = json_val.clone();
        bad["open_orders"][0]["state"] = json!(bad_state);
        assert!(serde_json::from_value::<AccountLedgerProjectionV1>(bad).is_err());
    }
    let mut bad_mode = json_val.clone();
    bad_mode["account_mode"] = json!("paper");
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(bad_mode).is_err());
}

#[test]
fn end_to_end_account_ledger_to_frozen_projection_roundtrip() {
    let base_ts_us: u64 = 1_796_789_095_000_000; // 2026-12-09T04:04:55Z
    let mut ledger = AccountLedger::with_account(
        AccountId::from("acct:paper-bybit-tokyo-v2"),
        VenueId::BYBIT_LINEAR,
        dec("50000"),
        base_ts_us,
    );

    for (sym, tick, lot) in [
        ("BTCUSDT", "0.1", "0.001"),
        ("ETHUSDT", "0.01", "0.01"),
        ("SOLUSDT", "0.01", "0.1"),
    ] {
        ledger.register_instrument(LedgerInstrument {
            symbol: Symbol::new(sym),
            venue_symbol: sym.to_string(),
            venue: VenueId::BYBIT_LINEAR,
            asset_class: AssetClass::Crypto,
            product_type: ProductType::Perp,
            precision: Some(
                InstrumentPrecision::new(
                    DecimalStep::from_str_exact(tick).unwrap(),
                    DecimalStep::from_str_exact(lot).unwrap(),
                    LotQty::from_lots(1),
                    None,
                    dec("5"),
                    None,
                )
                .unwrap(),
            ),
        });
    }

    // 1. BTCUSDT long filled (+0.015 @ 96250.5) + fee
    let btc_env = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(dec("0.015")),
                order_type: OrderType::Limit,
                price: Some(Price(dec("96250.5"))),
                time_in_force: TimeInForce::PostOnly,
                strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(base_ts_us, base_ts_us + 60_000_000),
    )
    .with_client_order_id("monday-cli-btc-1")
    .with_account_id(AccountId::from("acct:paper-bybit-tokyo-v2"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: btc_env,
            timestamp_us: base_ts_us + 100_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("bybit-ord-btc-1".into()),
            client_order_id: Some("monday-cli-btc-1".into()),
            account_id: Some(AccountId::from("acct:paper-bybit-tokyo-v2")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("0.015")),
            requested_price: Some(Price(dec("96250.5"))),
            strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            is_venue_ack: true,
            timestamp_us: base_ts_us + 200_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("bybit-ord-btc-1".into()),
            fill_id: "fill-btc-1".into(),
            price: Price(dec("96250.5")),
            quantity: Quantity(dec("0.015")),
            timestamp_us: base_ts_us + 300_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFee {
            order_id: OrderId("bybit-ord-btc-1".into()),
            fee_id: "fee-btc-1".into(),
            amount: dec("0.2887515"),
            timestamp_us: base_ts_us + 300_100,
        })
        .unwrap();

    // 2. ETHUSDT opened then closed flat -> MUST NOT appear in projection positions!
    let eth_open = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("ETHUSDT"),
                side: Side::Buy,
                quantity: Quantity(dec("0.5")),
                order_type: OrderType::Limit,
                price: Some(Price(dec("3600"))),
                time_in_force: TimeInForce::GTC,
                strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(base_ts_us, base_ts_us + 60_000_000),
    )
    .with_client_order_id("monday-cli-eth-open")
    .with_account_id(AccountId::from("acct:paper-bybit-tokyo-v2"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: eth_open,
            timestamp_us: base_ts_us + 400_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("bybit-ord-eth-open".into()),
            client_order_id: Some("monday-cli-eth-open".into()),
            account_id: Some(AccountId::from("acct:paper-bybit-tokyo-v2")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("0.5")),
            requested_price: Some(Price(dec("3600"))),
            strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            is_venue_ack: true,
            timestamp_us: base_ts_us + 410_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("bybit-ord-eth-open".into()),
            fill_id: "fill-eth-open".into(),
            price: Price(dec("3600")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: base_ts_us + 420_000,
        })
        .unwrap();

    let mut eth_close_lc = OrderIntentLifecycle::new(base_ts_us, base_ts_us + 60_000_000);
    eth_close_lc.reduce_only = true;
    let eth_close = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("ETHUSDT"),
                side: Side::Sell,
                quantity: Quantity(dec("0.5")),
                order_type: OrderType::Limit,
                price: Some(Price(dec("3650"))),
                time_in_force: TimeInForce::IOC,
                strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        eth_close_lc,
    )
    .with_client_order_id("monday-cli-eth-close")
    .with_account_id(AccountId::from("acct:paper-bybit-tokyo-v2"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: eth_close,
            timestamp_us: base_ts_us + 430_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("bybit-ord-eth-close".into()),
            client_order_id: Some("monday-cli-eth-close".into()),
            account_id: Some(AccountId::from("acct:paper-bybit-tokyo-v2")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("ETHUSDT"),
            side: Side::Sell,
            quantity: Quantity(dec("0.5")),
            requested_price: Some(Price(dec("3650"))),
            strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            is_venue_ack: true,
            timestamp_us: base_ts_us + 440_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("bybit-ord-eth-close".into()),
            fill_id: "fill-eth-close".into(),
            price: Price(dec("3650")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: base_ts_us + 450_000,
        })
        .unwrap();

    // 3. SOLUSDT PartiallyFilled open order (2.5 orig, 0.5 filled -> 2.0 rem)
    let sol_env = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("SOLUSDT"),
                side: Side::Buy,
                quantity: Quantity(dec("2.5")),
                order_type: OrderType::Limit,
                price: Some(Price(dec("218.45"))),
                time_in_force: TimeInForce::PostOnly,
                strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        OrderIntentLifecycle::new(base_ts_us, base_ts_us + 60_000_000),
    )
    .with_client_order_id("monday-cli-9001")
    .with_account_id(AccountId::from("acct:paper-bybit-tokyo-v2"));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: sol_env,
            timestamp_us: base_ts_us + 500_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("bybit-paper-ord-9001".into()),
            client_order_id: Some("monday-cli-9001".into()),
            account_id: Some(AccountId::from("acct:paper-bybit-tokyo-v2")),
            venue: Some(VenueId::BYBIT_LINEAR),
            symbol: Symbol::new("SOLUSDT"),
            side: Side::Buy,
            quantity: Quantity(dec("2.5")),
            requested_price: Some(Price(dec("218.45"))),
            strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            is_venue_ack: true,
            timestamp_us: base_ts_us + 510_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::ApplyFill {
            order_id: OrderId("bybit-paper-ord-9001".into()),
            fill_id: "fill-sol-1".into(),
            price: Price(dec("218.45")),
            quantity: Quantity(dec("0.5")),
            timestamp_us: base_ts_us + 520_000,
        })
        .unwrap();

    // 4. BTCUSDT PendingNew reduce_only Market order (limit_price = null, order_id falls back to cid)
    let mut mkt_lc = OrderIntentLifecycle::new(base_ts_us, base_ts_us + 60_000_000);
    mkt_lc.reduce_only = true;
    mkt_lc.max_slippage_bps = Some(50);
    let mut btc_mkt = OrderIntentEnvelope::new(
        OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Sell,
                quantity: Quantity(dec("0.015")),
                order_type: OrderType::Market,
                price: None,
                time_in_force: TimeInForce::IOC,
                strategy_id: "sv:strategy-b-gbdt-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        ),
        mkt_lc,
    )
    .with_client_order_id("monday-cli-9002")
    .with_account_id(AccountId::from("acct:paper-bybit-tokyo-v2"));
    btc_mkt.price_reference = Some(ExecutionPriceReference {
        venue: VenueId::BYBIT_LINEAR,
        symbol: Symbol::new("BTCUSDT"),
        side: Side::Sell,
        price: Price(dec("96000")),
        book_sequence: 10,
        received_at: LocalReceiveTimestamp::new(base_ts_us + 530_000),
    });
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: btc_mkt,
            timestamp_us: base_ts_us + 540_000,
        })
        .unwrap();

    // 5. Mark prices & reconcile snapshot
    ledger
        .apply(LedgerAction::MarkPrices {
            prices: HashMap::from([
                (Symbol::new("BTCUSDT"), Price(dec("96042.5"))),
                (Symbol::new("SOLUSDT"), Price(dec("220.05"))),
            ]),
            timestamp_us: base_ts_us + 600_000,
        })
        .unwrap();

    ledger
        .apply(LedgerAction::ReconcileSnapshot {
            exchange_orders: vec![OpenOrder {
                order_id: OrderId("bybit-paper-ord-9001".into()),
                client_order_id: Some("monday-cli-9001".into()),
                symbol: Symbol::new("SOLUSDT"),
                side: Side::Buy,
                order_type: OrderType::Limit,
                original_quantity: Quantity(dec("2.5")),
                remaining_quantity: Quantity(dec("2")),
                filled_quantity: Quantity(dec("0.5")),
                price: Some(Price(dec("218.45"))),
                status: OrderStatus::PartiallyFilled,
                created_at: base_ts_us + 510_000,
                updated_at: base_ts_us + 650_000,
            }],
            exchange_positions: None,
            exchange_cash_balance: None,
            exchange_account_readback: None,
            reconciled_at_us: base_ts_us + 700_000,
        })
        .unwrap();

    // Project 1:1 from pure in-process AccountLedger -> cold AccountLedgerProjectionV1
    let proj_input = ledger.view().projection_input();
    let projection = project_from_input(
        proj_input,
        timestamp_us_to_utc(base_ts_us + 800_000).unwrap(),
        AccountModeV1::PaperOnlyZeroRealMoney,
    );
    projection.validate().expect("E2E projection validates");

    // Verify 1:1 fidelity
    assert_eq!(projection.ledger_sequence, ledger.sequence());
    assert!(projection.hot_path_foundry_calls_forbidden);
    assert_eq!(projection.positions.len(), 2); // BTCUSDT & SOLUSDT only; closed ETHUSDT excluded!
    assert_eq!(projection.positions[0].symbol, "BTCUSDT");
    assert_eq!(projection.positions[0].exact_decimal_qty, "0.015");
    assert_eq!(projection.positions[0].vwap_price, "96250.5");
    assert_eq!(projection.positions[1].symbol, "SOLUSDT");
    assert_eq!(projection.positions[1].exact_decimal_qty, "0.5");
    assert_eq!(projection.positions[1].vwap_price, "218.45");
    assert_eq!(projection.open_orders.len(), 2);
    assert_eq!(projection.open_orders[0].client_order_id, "monday-cli-9001");
    assert_eq!(
        projection.open_orders[0].state,
        LedgerOpenOrderStateV1::PartiallyFilled
    );
    assert_eq!(projection.open_orders[1].client_order_id, "monday-cli-9002");
    assert_eq!(projection.open_orders[1].order_id, "monday-cli-9002");
    assert_eq!(projection.open_orders[1].limit_price, None);
    assert_eq!(
        projection.open_orders[1].state,
        LedgerOpenOrderStateV1::PendingNew
    );

    // Emit JSON round-trip check
    let serialized = serde_json::to_string(&projection).expect("serialize JSON");
    println!("ACCOUNT_LEDGER_PROJECTION_V1_SAMPLE={serialized}");
    let reparsed: AccountLedgerProjectionV1 =
        serde_json::from_str(&serialized).expect("reparse JSON");
    assert_eq!(reparsed, projection);
    reparsed.validate().expect("reparsed validates");
}

#[test]
fn empty_projection_mode_conversions_and_timestamp_bounds() {
    use hft_governance_contracts::attribution::AttributionMode;

    assert_eq!(
        AccountModeV1::from(AttributionMode::Paper).to_string(),
        "PAPER_ONLY_ZERO_REAL_MONEY"
    );
    assert_eq!(
        AccountModeV1::from(AttributionMode::Shadow).to_string(),
        "SHADOW"
    );
    assert_eq!(
        AccountModeV1::from(AttributionMode::LiveSmall).to_string(),
        "LIVE_SMALL"
    );
    assert_eq!(AccountModeV1::Live.as_str(), "LIVE");
    assert!(matches!(
        timestamp_us_to_utc(u64::MAX),
        Err(AccountLedgerProjectionError::InvalidTimestamp(_))
    ));

    let empty = AccountLedgerProjectionV1::new(AccountLedgerProjectionParams {
        projected_at: ts("2026-12-09T04:05:00Z"),
        ledger_sequence: 0,
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        portfolio_id: "pf:paper-strategy-b-gbdt-v2".to_string(),
        account_mode: AccountModeV1::PaperOnlyZeroRealMoney,
        positions: vec![],
        open_orders: vec![],
        reconciliation: LedgerReconciliationProjectionV1 {
            exchange_reconciled: true,
            mismatch_count: 0,
            last_reconciled_at: ts("2026-12-09T04:05:00Z"),
        },
        monday_v2_refs: MondayV2RefsV1 {
            execution_venue_ref: "venue:bybit-usdt-perps".to_string(),
            trading_account_ref: "acct:paper-bybit-tokyo-v2".to_string(),
            strategy_version_ref: "sv:strategy-b-gbdt-v2".to_string(),
            portfolio_ref: "pf:paper-strategy-b-gbdt-v2".to_string(),
            latest_snapshot_ref: None,
            latest_receipt_ref: None,
        },
    })
    .expect("empty projection finalizes");
    empty.validate().expect("empty projection validates");
    println!(
        "ACCOUNT_LEDGER_PROJECTION_V1_EMPTY_SAMPLE={}",
        serde_json::to_string(&empty).expect("serialize empty")
    );
}
