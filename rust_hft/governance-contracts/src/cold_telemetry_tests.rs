use super::*;
use crate::account_ledger_projection::AccountLedgerProjectionV1;
use serde_json::{json, Value};

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid RFC-3339 timestamp")
        .with_timezone(&Utc)
}

fn minimal_rollup() -> ExecutionQualityRollup {
    ExecutionQualityRollup {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION.to_string(),
        generated_at: ts("2026-12-09T04:00:00Z"),
        strategy_version_id: "sv:strategy-b-gbdt-v2".to_string(),
        account_id: "acct:paper-bybit-tokyo-v2".to_string(),
        venue_id: "venue:bybit-usdt-perps".to_string(),
        environment: ExecutionEnvironment::Paper,
        window_from: ts("2026-12-08T04:00:00Z"),
        window_to: ts("2026-12-09T04:00:00Z"),
        trade_count: 18,
        tp_hits: 12,
        sl_hits: 2,
        ttl_exits: 4,
        selectivity_counters: SelectivityCounters {
            post_only_reject_count: 5,
            cancel_race_fill_count: 1,
            partial_fill_count: 3,
            burst_latency_applied_count: 2,
            missed_touch_queue_count: 7,
        },
        realized_half_spread_p50_bps: 1.8,
        realized_half_spread_p90_bps: 4.2,
        mean_net_bps: -2.35,
        max_drawdown_pct: 1.45,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: None,
        evaluated_armed_signals: None,
        missed_deep_wicks_count: None,
        top_symbol: None,
        top_symbol_share_pct: None,
        questdb_table_ref: None,
        portfolio_snapshot_id: None,
        execution_receipt_ids: None,
        notes: None,
        feed_validity_transitions: None,
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    }
}

fn sample_onchain_checks() -> Vec<OnchainStateCheck> {
    vec![
        OnchainStateCheck {
            chain_id: 137,
            venue: "polymarket:polygon".to_string(),
            reorg_resync_count: 1,
            window_drift_count: 0,
            bloom_retry_timeouts: 2,
            last_verified_block: 65_123_456,
            chain_ref: None,
        },
        OnchainStateCheck {
            chain_id: 1,
            venue: "univ3:ethereum".to_string(),
            reorg_resync_count: 0,
            window_drift_count: 1,
            bloom_retry_timeouts: 0,
            last_verified_block: 21_000_042,
            chain_ref: None,
        },
    ]
}

fn sample_markouts() -> FillMarkoutsBps {
    FillMarkoutsBps {
        h0s: "-5.5".to_string(),
        h1s: "4.5".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 7,
    }
}

#[test]
fn minimal_rollup_finalizes_validates_and_omits_none_optional_fields() {
    let finalized = minimal_rollup().finalize().expect("finalize minimal");
    finalized.validate().expect("validate minimal");
    assert!(digest(&finalized.payload_digest));

    // Legacy pre-P2-1 digest parity: struct with exact pre-P2-1 declaration order (no fill_markouts_bps).
    #[derive(Serialize)]
    struct LegacyPreP21DigestInput<'a> {
        schema_version: &'a str,
        generated_at: DateTime<Utc>,
        strategy_version_id: &'a str,
        account_id: &'a str,
        venue_id: &'a str,
        environment: ExecutionEnvironment,
        window_from: DateTime<Utc>,
        window_to: DateTime<Utc>,
        trade_count: u64,
        tp_hits: u64,
        sl_hits: u64,
        ttl_exits: u64,
        selectivity_counters: SelectivityCounters,
        realized_half_spread_p50_bps: f64,
        realized_half_spread_p90_bps: f64,
        mean_net_bps: f64,
        max_drawdown_pct: f64,
    }
    let legacy_pre_digest = LegacyPreP21DigestInput {
        schema_version: EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION,
        generated_at: ts("2026-12-09T04:00:00Z"),
        strategy_version_id: "sv:strategy-b-gbdt-v2",
        account_id: "acct:paper-bybit-tokyo-v2",
        venue_id: "venue:bybit-usdt-perps",
        environment: ExecutionEnvironment::Paper,
        window_from: ts("2026-12-08T04:00:00Z"),
        window_to: ts("2026-12-09T04:00:00Z"),
        trade_count: 18,
        tp_hits: 12,
        sl_hits: 2,
        ttl_exits: 4,
        selectivity_counters: SelectivityCounters {
            post_only_reject_count: 5,
            cancel_race_fill_count: 1,
            partial_fill_count: 3,
            burst_latency_applied_count: 2,
            missed_touch_queue_count: 7,
        },
        realized_half_spread_p50_bps: 1.8,
        realized_half_spread_p90_bps: 4.2,
        mean_net_bps: -2.35,
        max_drawdown_pct: 1.45,
    };
    assert_eq!(
        finalized.payload_digest,
        canonical_hash(&legacy_pre_digest).expect("legacy canonical hash"),
        "None fill_markouts_bps must preserve byte-for-byte pre-P2-1 payload_digest"
    );
    assert_eq!(
        finalized.payload_digest,
        "c0be2ade17b2f5a42145844f5056fd0ce53be64cf1f90ad6b72ac7a548c9604b"
    );

    let serialized: Value = serde_json::to_value(&finalized).expect("serialize");
    let obj = serialized.as_object().expect("json object");
    assert_eq!(
        obj.len(),
        18,
        "minimal rollup must emit exactly 18 required fields"
    );
    for omitted in [
        "fill_selectivity_gap_bps",
        "evaluated_armed_signals",
        "missed_deep_wicks_count",
        "top_symbol",
        "top_symbol_share_pct",
        "questdb_table_ref",
        "portfolio_snapshot_id",
        "execution_receipt_ids",
        "notes",
        "feed_validity_transitions",
        "oms_reject_escalation",
        "fill_markouts_bps",
        "onchain_state_checks",
    ] {
        assert!(
            !obj.contains_key(omitted),
            "None optional field '{omitted}' must be omitted, never emitted as null"
        );
    }

    let roundtrip: ExecutionQualityRollup =
        serde_json::from_value(serialized).expect("roundtrip deserialize");
    assert_eq!(roundtrip, finalized);
    roundtrip.validate().expect("roundtrip validates");
}

#[test]
fn full_rollup_roundtrips_and_validates_all_environments() {
    for env in [
        ExecutionEnvironment::Paper,
        ExecutionEnvironment::Shadow,
        ExecutionEnvironment::LiveSmall,
        ExecutionEnvironment::Live,
    ] {
        let mut rollup = minimal_rollup();
        rollup.venue_id = "venue:binance-usdm-perps".to_string();
        rollup.environment = env;
        rollup.mean_net_bps = 14.8;
        rollup.fill_selectivity_gap_bps = Some(-3.2);
        rollup.evaluated_armed_signals = Some(142);
        rollup.missed_deep_wicks_count = Some(9);
        rollup.top_symbol = Some("SOLUSDT".to_string());
        rollup.top_symbol_share_pct = Some(22.2);
        rollup.questdb_table_ref =
            Some("questdb:monday_exec_telemetry.exec_fills_us_v1".to_string());
        rollup.portfolio_snapshot_id = Some("snap:paper-b-v2-20261209T0400".to_string());
        rollup.execution_receipt_ids = Some(vec!["rcpt:exec:dep-001:rev-3:activate".to_string()]);
        rollup.notes =
            Some("24h cold rollup synced to QuestDB and MondayV2 Ontology SQL.".to_string());
        rollup.feed_validity_transitions = Some(FeedValidityTransitions {
            stale_count: 2,
            crossed_count: 1,
            gapped_count: 3,
            cancel_all_triggers: 4,
        });
        rollup.oms_reject_escalation = Some(OmsRejectEscalation {
            cancel_rejected_count: 3,
            pending_fill_transitions: 1,
            expected_reject_cooldowns: 2,
            fatal_reject_halts: 0,
        });
        rollup.fill_markouts_bps = Some(sample_markouts());
        rollup.onchain_state_checks = Some(sample_onchain_checks());

        let finalized = rollup.finalize().expect("finalize full");
        finalized.validate().expect("validate full");
        let json_str = serde_json::to_string(&finalized).expect("json");
        let parsed: ExecutionQualityRollup = serde_json::from_str(&json_str).expect("parse");
        assert_eq!(parsed, finalized);
        parsed.validate().expect("parsed full validates");
    }
}

#[test]
fn fill_markouts_bps_digest_detects_tampering_on_all_seven_fields() {
    let mut rollup = minimal_rollup();
    rollup.fill_markouts_bps = Some(sample_markouts());
    let finalized = rollup.finalize().expect("finalize with markouts");
    finalized.validate().expect("validate with markouts");

    let legacy = minimal_rollup().finalize().expect("finalize legacy");
    assert_ne!(
        finalized.payload_digest, legacy.payload_digest,
        "Some(fill_markouts_bps) must alter payload_digest"
    );

    type MarkoutMutator = (&'static str, fn(&mut FillMarkoutsBps));
    let mutations: [MarkoutMutator; 7] = [
        ("h0s", |m| m.h0s = "-5.4".to_string()),
        ("h1s", |m| m.h1s = "4.6".to_string()),
        ("h2s", |m| m.h2s = "14.6".to_string()),
        ("h4s", |m| m.h4s = "34.6".to_string()),
        ("h8s", |m| m.h8s = "-25.4".to_string()),
        ("h16s", |m| m.h16s = "44.6".to_string()),
        ("sample_count", |m| m.sample_count = 8),
    ];
    for (field, mutate) in mutations {
        let mut tampered = finalized.clone();
        mutate(tampered.fill_markouts_bps.as_mut().expect("markouts"));
        assert_eq!(
            tampered.validate().unwrap_err(),
            ColdTelemetryError::PayloadDigestMismatch,
            "tampering fill_markouts_bps.{field} must fail digest verification"
        );
    }
}

#[test]
fn fill_markouts_bps_rejects_invalid_decimal_strings_unknown_keys_and_projection_smuggling() {
    for bad in [
        "",
        "NaN",
        "Infinity",
        "-Infinity",
        "+1.0",
        "1e-5",
        "1E5",
        "01",
        "-01",
        "00.5",
        " 1.0",
        "1.0 ",
        "1.",
        ".5",
        "-",
    ] {
        let mut rollup = minimal_rollup();
        let mut markouts = sample_markouts();
        markouts.h4s = bad.to_string();
        rollup.fill_markouts_bps = Some(markouts);
        assert!(
            matches!(
                rollup.finalize().unwrap_err(),
                ColdTelemetryError::InvalidSignedDecimal {
                    field: "fill_markouts_bps.h4s",
                    ..
                }
            ),
            "must reject invalid decimal string '{bad}'"
        );
    }

    // Valid canonical zero and fractional strings pass.
    let mut valid_zero = minimal_rollup();
    valid_zero.fill_markouts_bps = Some(FillMarkoutsBps {
        h0s: "0".to_string(),
        h1s: "0.000001".to_string(),
        h2s: "-0.000001".to_string(),
        h4s: "123.456789".to_string(),
        h8s: "-999".to_string(),
        h16s: "0".to_string(),
        sample_count: 0,
    });
    valid_zero
        .finalize()
        .expect("valid canonical zero/fractional markouts")
        .validate()
        .expect("validate");

    let finalized = minimal_rollup().finalize().expect("finalize");
    let base = serde_json::to_value(&finalized).expect("to_value");

    // Unknown subfield inside fill_markouts_bps fails closed.
    let mut extra_field = base.clone();
    extra_field.as_object_mut().expect("obj").insert(
        "fill_markouts_bps".to_string(),
        json!({
            "h0s": "0",
            "h1s": "0",
            "h2s": "0",
            "h4s": "0",
            "h8s": "0",
            "h16s": "0",
            "sample_count": 1,
            "extra": "bad"
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_field).is_err());

    // Negative sample_count fails closed.
    let mut neg_count = base.clone();
    neg_count.as_object_mut().expect("obj").insert(
        "fill_markouts_bps".to_string(),
        json!({
            "h0s": "0",
            "h1s": "0",
            "h2s": "0",
            "h4s": "0",
            "h8s": "0",
            "h16s": "0",
            "sample_count": -1
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_count).is_err());

    // Smuggling fill_markouts_bps onto AccountLedgerProjectionV1 fails closed.
    let bad_projection = json!({
        "schema_version": "monday.account_ledger_projection.v1",
        "projected_at": "2026-12-09T04:00:00Z",
        "hot_path_foundry_calls_forbidden": true,
        "ledger_sequence": 1,
        "strategy_version_id": "sv:strategy-b-gbdt-v2",
        "account_id": "acct:paper-bybit-tokyo-v2",
        "venue_id": "venue:bybit-usdt-perps",
        "portfolio_id": "pf:paper-strategy-b-gbdt-v2",
        "account_mode": "PAPER_ONLY_ZERO_REAL_MONEY",
        "positions": [],
        "open_orders": [],
        "reconciliation": {
            "exchange_reconciled": true,
            "mismatch_count": 0,
            "last_reconciled_at": "2026-12-09T04:00:00Z"
        },
        "monday_v2_refs": {
            "execution_venue_ref": "venue:bybit-usdt-perps",
            "trading_account_ref": "acct:paper-bybit-tokyo-v2",
            "strategy_version_ref": "sv:strategy-b-gbdt-v2",
            "portfolio_ref": "pf:paper-strategy-b-gbdt-v2"
        },
        "payload_digest": "0".repeat(64),
        "fill_markouts_bps": {
            "h0s": "0",
            "h1s": "0",
            "h2s": "0",
            "h4s": "0",
            "h8s": "0",
            "h16s": "0",
            "sample_count": 1
        }
    });
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(bad_projection).is_err());
}

#[test]
fn onchain_state_checks_digest_distinguishes_none_vs_empty_and_detects_tampering() {
    let legacy = minimal_rollup().finalize().expect("finalize legacy");
    let mut with_empty = minimal_rollup();
    with_empty.onchain_state_checks = Some(Vec::new());
    let with_empty = with_empty.finalize().expect("finalize empty checks");
    with_empty.validate().expect("validate empty checks");
    assert_ne!(
        with_empty.payload_digest, legacy.payload_digest,
        "Some(vec![]) must produce a distinct digest from None"
    );

    let mut with_checks = minimal_rollup();
    with_checks.onchain_state_checks = Some(sample_onchain_checks());
    let finalized = with_checks.finalize().expect("finalize with checks");
    finalized.validate().expect("validate with checks");
    assert_ne!(finalized.payload_digest, with_empty.payload_digest);

    type CheckMutator = (&'static str, fn(&mut OnchainStateCheck));
    let mutations: [CheckMutator; 6] = [
        ("chain_id", |c| c.chain_id = 42_161),
        ("venue", |c| c.venue = "polymarket:tampered".to_string()),
        ("reorg_resync_count", |c| c.reorg_resync_count = 9),
        ("window_drift_count", |c| c.window_drift_count = 3),
        ("bloom_retry_timeouts", |c| c.bloom_retry_timeouts = 4),
        ("last_verified_block", |c| {
            c.last_verified_block = 65_123_457
        }),
    ];
    for (field, mutate) in mutations {
        let mut tampered = finalized.clone();
        mutate(&mut tampered.onchain_state_checks.as_mut().expect("checks")[0]);
        assert_eq!(
            tampered.validate().unwrap_err(),
            ColdTelemetryError::PayloadDigestMismatch,
            "tampering onchain_state_checks[0].{field} must fail digest verification"
        );
    }
}

#[test]
fn onchain_state_checks_rejects_invalid_fields_bare_object_and_projection_smuggling() {
    // chain_id == 0 fails closed.
    let mut bad_chain = minimal_rollup();
    bad_chain.onchain_state_checks = Some(vec![OnchainStateCheck {
        chain_id: 0,
        venue: "polymarket:polygon".to_string(),
        reorg_resync_count: 0,
        window_drift_count: 0,
        bloom_retry_timeouts: 0,
        last_verified_block: 100,
        chain_ref: None,
    }]);
    assert_eq!(
        bad_chain.finalize().unwrap_err(),
        ColdTelemetryError::InvalidOnchainChainId
    );

    // Empty and >128-byte venue strings fail closed.
    for bad_venue in ["", "   ", &"v".repeat(129)] {
        let mut bad = minimal_rollup();
        bad.onchain_state_checks = Some(vec![OnchainStateCheck {
            chain_id: 1,
            venue: bad_venue.to_string(),
            reorg_resync_count: 0,
            window_drift_count: 0,
            bloom_retry_timeouts: 0,
            last_verified_block: 100,
            chain_ref: None,
        }]);
        assert!(
            bad.finalize().is_err(),
            "must reject venue len={}",
            bad_venue.len()
        );
    }

    // Bare object (not array) and unknown subfield fail closed on deserialization.
    let base = minimal_rollup().finalize().expect("finalize base");
    let mut bare_obj = serde_json::to_value(&base).expect("to_value");
    bare_obj.as_object_mut().unwrap().insert(
        "onchain_state_checks".to_string(),
        json!({
            "chain_id": 1,
            "venue": "univ3:ethereum",
            "reorg_resync_count": 0,
            "window_drift_count": 0,
            "bloom_retry_timeouts": 0,
            "last_verified_block": 1
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(bare_obj).is_err());

    let mut extra_field = serde_json::to_value(&base).expect("to_value");
    extra_field.as_object_mut().unwrap().insert(
        "onchain_state_checks".to_string(),
        json!([{
            "chain_id": 1,
            "venue": "univ3:ethereum",
            "reorg_resync_count": 0,
            "window_drift_count": 0,
            "bloom_retry_timeouts": 0,
            "last_verified_block": 1,
            "unexpected": true
        }]),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_field).is_err());

    // Smuggling onchain_state_checks onto AccountLedgerProjectionV1 fails closed.
    let bad_projection = json!({
        "schema_version": "monday.account_ledger_projection.v1",
        "projected_at": "2026-12-09T04:00:00Z",
        "hot_path_foundry_calls_forbidden": true,
        "ledger_sequence": 1,
        "strategy_version_id": "sv:strategy-b-gbdt-v2",
        "account_id": "acct:paper-bybit-tokyo-v2",
        "venue_id": "venue:bybit-usdt-perps",
        "portfolio_id": "pf:paper-strategy-b-gbdt-v2",
        "account_mode": "PAPER_ONLY_ZERO_REAL_MONEY",
        "positions": [],
        "open_orders": [],
        "reconciliation": {
            "exchange_reconciled": true,
            "mismatch_count": 0,
            "last_reconciled_at": "2026-12-09T04:00:00Z"
        },
        "monday_v2_refs": {
            "execution_venue_ref": "venue:bybit-usdt-perps",
            "trading_account_ref": "acct:paper-bybit-tokyo-v2",
            "strategy_version_ref": "sv:strategy-b-gbdt-v2",
            "portfolio_ref": "pf:paper-strategy-b-gbdt-v2"
        },
        "payload_digest": "0".repeat(64),
        "onchain_state_checks": []
    });
    assert!(serde_json::from_value::<AccountLedgerProjectionV1>(bad_projection).is_err());
}

#[test]
fn zero_trade_rollup_accepts_explicit_null_only_for_nullable_optional_fields() {
    let mut zero_trade = minimal_rollup();
    zero_trade.trade_count = 0;
    zero_trade.tp_hits = 0;
    zero_trade.sl_hits = 0;
    zero_trade.ttl_exits = 0;
    zero_trade.realized_half_spread_p50_bps = 0.0;
    zero_trade.realized_half_spread_p90_bps = 0.0;
    zero_trade.mean_net_bps = 0.0;
    zero_trade.max_drawdown_pct = 0.0;
    let finalized = zero_trade.finalize().expect("finalize zero trade");

    let mut val = serde_json::to_value(&finalized).expect("to_value");
    let obj = val.as_object_mut().expect("object");
    obj.insert("fill_selectivity_gap_bps".to_string(), Value::Null);
    obj.insert("top_symbol".to_string(), Value::Null);
    obj.insert("top_symbol_share_pct".to_string(), Value::Null);

    let parsed: ExecutionQualityRollup =
        serde_json::from_value(val).expect("nullable fields accept explicit null");
    assert_eq!(parsed.fill_selectivity_gap_bps, None);
    assert_eq!(parsed.top_symbol, None);
    assert_eq!(parsed.top_symbol_share_pct, None);
    parsed.validate().expect("zero-trade rollup validates");

    // All 9 non-nullable optional fields MUST reject explicit null on deserialization.
    for non_nullable in [
        "evaluated_armed_signals",
        "missed_deep_wicks_count",
        "questdb_table_ref",
        "portfolio_snapshot_id",
        "execution_receipt_ids",
        "notes",
        "feed_validity_transitions",
        "oms_reject_escalation",
        "fill_markouts_bps",
        "onchain_state_checks",
    ] {
        let mut bad = serde_json::to_value(&finalized).expect("to_value");
        bad.as_object_mut()
            .expect("object")
            .insert(non_nullable.to_string(), Value::Null);
        let err = serde_json::from_value::<ExecutionQualityRollup>(bad)
            .expect_err("non-nullable optional field must reject explicit null");
        assert!(
            err.to_string().contains("null") || err.to_string().contains("invalid type"),
            "unexpected error for {non_nullable}: {err}"
        );
    }
}

#[test]
fn negative_zero_normalizes_to_positive_zero_for_canonical_digest() {
    let mut with_pos_zero = minimal_rollup();
    with_pos_zero.realized_half_spread_p50_bps = 0.0;
    with_pos_zero.realized_half_spread_p90_bps = 0.0;
    with_pos_zero.mean_net_bps = 0.0;
    with_pos_zero.max_drawdown_pct = 0.0;
    with_pos_zero.fill_selectivity_gap_bps = Some(0.0);
    with_pos_zero.top_symbol_share_pct = Some(0.0);

    let mut with_neg_zero = with_pos_zero.clone();
    with_neg_zero.realized_half_spread_p50_bps = -0.0;
    with_neg_zero.realized_half_spread_p90_bps = -0.0;
    with_neg_zero.mean_net_bps = -0.0;
    with_neg_zero.max_drawdown_pct = -0.0;
    with_neg_zero.fill_selectivity_gap_bps = Some(-0.0);
    with_neg_zero.top_symbol_share_pct = Some(-0.0);

    let digest_pos = with_pos_zero
        .calculated_payload_digest()
        .expect("pos digest");
    let digest_neg = with_neg_zero
        .calculated_payload_digest()
        .expect("neg digest");
    assert_eq!(digest_pos, digest_neg);

    let finalized_neg = with_neg_zero.finalize().expect("finalize neg zero");
    assert!(finalized_neg.mean_net_bps.is_sign_positive());
    assert_eq!(finalized_neg.payload_digest, digest_pos);
}

#[test]
fn rejects_invalid_metrics_bounds_windows_ids_and_tampered_digest() {
    let mut bad = minimal_rollup();
    bad.realized_half_spread_p50_bps = -0.1;
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::NegativeMetric("realized_half_spread_p50_bps")
    );

    let mut bad = minimal_rollup();
    bad.realized_half_spread_p90_bps = -0.01;
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::NegativeMetric("realized_half_spread_p90_bps")
    );

    let mut bad = minimal_rollup();
    bad.max_drawdown_pct = -1.0;
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::NegativeMetric("max_drawdown_pct")
    );

    for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut bad = minimal_rollup();
        bad.mean_net_bps = non_finite;
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::NonFiniteMetric("mean_net_bps")
        );

        let mut bad_gap = minimal_rollup();
        bad_gap.fill_selectivity_gap_bps = Some(non_finite);
        assert_eq!(
            bad_gap.finalize().unwrap_err(),
            ColdTelemetryError::NonFiniteMetric("fill_selectivity_gap_bps")
        );
    }

    for out_of_range in [-0.1, 100.1] {
        let mut bad = minimal_rollup();
        bad.top_symbol_share_pct = Some(out_of_range);
        assert_eq!(
            bad.finalize().unwrap_err(),
            ColdTelemetryError::PercentageOutOfRange("top_symbol_share_pct")
        );
    }

    let mut bad = minimal_rollup();
    bad.window_from = ts("2026-12-10T04:00:00Z");
    bad.window_to = ts("2026-12-09T04:00:00Z");
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::InvalidWindow
    );

    let mut bad = minimal_rollup();
    bad.schema_version = "monday.execution_quality_rollup.v2".to_string();
    assert!(matches!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::InvalidSchemaVersion(_)
    ));

    let mut bad = minimal_rollup();
    bad.questdb_table_ref = Some("   ".to_string());
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::EmptyField("questdb_table_ref")
    );

    let mut bad = minimal_rollup();
    bad.top_symbol = Some("X".repeat(65));
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::FieldTooLong {
            field: "top_symbol",
            max: 64
        }
    );

    let mut bad = minimal_rollup();
    bad.strategy_version_id = "s".repeat(257);
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::FieldTooLong {
            field: "strategy_version_id",
            max: 256
        }
    );

    let mut bad = minimal_rollup();
    bad.execution_receipt_ids = Some(vec!["rcpt:exec:ok".to_string(), "".to_string()]);
    assert_eq!(
        bad.finalize().unwrap_err(),
        ColdTelemetryError::EmptyField("execution_receipt_ids")
    );

    let finalized = minimal_rollup().finalize().expect("finalize");
    for bad_digest in [
        "abc".to_string(),
        "A".repeat(64),
        "g".repeat(64),
        format!("{}0", finalized.payload_digest),
    ] {
        let mut tampered = finalized.clone();
        tampered.payload_digest = bad_digest;
        assert_eq!(
            tampered.validate().unwrap_err(),
            ColdTelemetryError::InvalidPayloadDigest
        );
    }

    let mut tampered_metric = finalized.clone();
    tampered_metric.mean_net_bps += 0.5;
    assert_eq!(
        tampered_metric.validate().unwrap_err(),
        ColdTelemetryError::PayloadDigestMismatch
    );
}

#[test]
fn rejects_unknown_fields_and_invalid_enum_or_counters_on_deserialize() {
    let finalized = minimal_rollup().finalize().expect("finalize");
    let base = serde_json::to_value(&finalized).expect("to_value");

    let mut extra_top = base.clone();
    extra_top
        .as_object_mut()
        .expect("object")
        .insert("extra_top_level_field".to_string(), json!(true));
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_top).is_err());

    let mut extra_counter = base.clone();
    extra_counter["selectivity_counters"]
        .as_object_mut()
        .expect("object")
        .insert("extra_counter".to_string(), json!(0));
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_counter).is_err());

    let mut neg_counter = base.clone();
    neg_counter["selectivity_counters"]["post_only_reject_count"] = json!(-1);
    assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_counter).is_err());

    let mut float_counter = base.clone();
    float_counter["selectivity_counters"]["partial_fill_count"] = json!(1.5);
    assert!(serde_json::from_value::<ExecutionQualityRollup>(float_counter).is_err());

    let mut missing_counter = base.clone();
    missing_counter["selectivity_counters"]
        .as_object_mut()
        .expect("object")
        .remove("missed_touch_queue_count");
    assert!(serde_json::from_value::<ExecutionQualityRollup>(missing_counter).is_err());

    let mut bad_env = base.clone();
    bad_env["environment"] = json!("testnet");
    assert!(serde_json::from_value::<ExecutionQualityRollup>(bad_env).is_err());

    let mut bad_ts = base.clone();
    bad_ts["window_from"] = json!("2026-12-08");
    assert!(serde_json::from_value::<ExecutionQualityRollup>(bad_ts).is_err());

    let mut extra_fvt = base.clone();
    extra_fvt.as_object_mut().expect("object").insert(
        "feed_validity_transitions".to_string(),
        json!({
            "stale_count": 1,
            "crossed_count": 0,
            "gapped_count": 2,
            "cancel_all_triggers": 3,
            "extra": 0
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_fvt).is_err());

    let mut neg_fvt = base.clone();
    neg_fvt.as_object_mut().expect("object").insert(
        "feed_validity_transitions".to_string(),
        json!({
            "stale_count": -1,
            "crossed_count": 0,
            "gapped_count": 0,
            "cancel_all_triggers": 0
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_fvt).is_err());

    let mut extra_oms = base.clone();
    extra_oms.as_object_mut().expect("object").insert(
        "oms_reject_escalation".to_string(),
        json!({
            "cancel_rejected_count": 1,
            "pending_fill_transitions": 0,
            "expected_reject_cooldowns": 2,
            "fatal_reject_halts": 0,
            "extra": 0
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(extra_oms).is_err());

    let mut neg_oms = base;
    neg_oms.as_object_mut().expect("object").insert(
        "oms_reject_escalation".to_string(),
        json!({
            "cancel_rejected_count": -1,
            "pending_fill_transitions": 0,
            "expected_reject_cooldowns": 0,
            "fatal_reject_halts": 0
        }),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(neg_oms).is_err());
}

#[test]
fn onchain_state_check_supports_solana_caip2_chain_ref_and_preserves_evm_parity() {
    // Legacy EVM JSON without chain_ref deserializes cleanly and omits chain_ref on re-serialization.
    let mut evm_rollup = minimal_rollup();
    evm_rollup.onchain_state_checks = Some(sample_onchain_checks());
    let evm_final = evm_rollup.finalize().expect("finalize evm checks");
    let evm_json = serde_json::to_value(&evm_final).expect("serialize evm");
    assert!(
        evm_json["onchain_state_checks"][0]
            .as_object()
            .expect("check obj")
            .get("chain_ref")
            .is_none(),
        "None chain_ref must be omitted to preserve legacy EVM digests"
    );
    let reparsed_evm: ExecutionQualityRollup =
        serde_json::from_value(evm_json).expect("reparse legacy evm json");
    assert_eq!(reparsed_evm, evm_final);
    reparsed_evm.validate().expect("reparsed evm validates");

    // Valid Solana CAIP-2 genesis prefix and named mainnet checks validate, round-trip, and enter digest.
    let sol_genesis = OnchainStateCheck::solana(
        "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
        "raydium_clmm:solana",
        0,
        1,
        0,
        482_444_719,
    );
    let sol_mainnet = OnchainStateCheck::solana(
        "solana:mainnet",
        "meteora_dlmm:solana",
        2,
        0,
        0,
        482_444_725,
    );
    let evm_explicit = OnchainStateCheck {
        chain_id: 137,
        venue: "polymarket:polygon".to_string(),
        reorg_resync_count: 0,
        window_drift_count: 0,
        bloom_retry_timeouts: 0,
        last_verified_block: 65_123_456,
        chain_ref: Some("eip155:137".to_string()),
    };

    let mut sol_rollup = minimal_rollup();
    sol_rollup.venue_id = "src:market:solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp:raydium-clmm".into();
    sol_rollup.onchain_state_checks = Some(vec![sol_genesis, sol_mainnet, evm_explicit]);
    let finalized = sol_rollup.finalize().expect("finalize solana rollup");
    finalized.validate().expect("validate solana rollup");

    let wire = serde_json::to_string(&finalized).expect("serialize solana rollup");
    let decoded: ExecutionQualityRollup =
        serde_json::from_str(&wire).expect("deserialize solana rollup");
    assert_eq!(decoded, finalized);
    decoded.validate().expect("decoded solana rollup validates");

    // Tampering chain_ref invalidates canonical payload_digest.
    let mut tampered = finalized.clone();
    tampered.onchain_state_checks.as_mut().expect("checks")[0].chain_ref =
        Some("solana:devnet".to_string());
    assert_eq!(
        tampered.validate().unwrap_err(),
        ColdTelemetryError::PayloadDigestMismatch
    );
}

#[test]
fn onchain_state_check_chain_ref_rejects_malformed_conflicting_or_null_values() {
    let invalid_cases: &[(u64, &str)] = &[
        (0, ""),
        (0, "solana"),
        (0, "solana:"),
        (0, ":mainnet"),
        (0, "SOLANA:mainnet"),
        (0, "solana:mainnet:extra"),
        (0, "solana:short"),
        (0, "solana:0OIl1111111111111111111111111111"),
        (1, "solana:mainnet"),
        (1, "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp"),
        (0, "eip155:1"),
        (137, "eip155:1"),
        (1, "eip155:01"),
        (0, "eip155:0"),
        (1, "move:sui-mainnet"),
        (0, "solana:mainnet with space"),
    ];
    for &(chain_id, chain_ref) in invalid_cases {
        let mut rollup = minimal_rollup();
        rollup.onchain_state_checks = Some(vec![OnchainStateCheck {
            chain_id,
            venue: "raydium:solana".to_string(),
            reorg_resync_count: 0,
            window_drift_count: 0,
            bloom_retry_timeouts: 0,
            last_verified_block: 482_444_719,
            chain_ref: Some(chain_ref.to_string()),
        }]);
        assert!(
            matches!(
                rollup.finalize().unwrap_err(),
                ColdTelemetryError::InvalidOnchainChainRef(_)
            ),
            "must reject chain_id={chain_id} chain_ref='{chain_ref}'"
        );
    }

    // >MAX_CHAIN_REF_LEN fails closed.
    let mut too_long = minimal_rollup();
    too_long.onchain_state_checks = Some(vec![OnchainStateCheck {
        chain_id: 0,
        venue: "raydium:solana".to_string(),
        reorg_resync_count: 0,
        window_drift_count: 0,
        bloom_retry_timeouts: 0,
        last_verified_block: 1,
        chain_ref: Some(format!("custom:{}", "a".repeat(MAX_CHAIN_REF_LEN))),
    }]);
    assert!(matches!(
        too_long.finalize().unwrap_err(),
        ColdTelemetryError::InvalidOnchainChainRef(_)
    ));

    // Explicit JSON null for chain_ref fails closed on deserialization.
    let base = minimal_rollup().finalize().expect("finalize base");
    let mut null_ref = serde_json::to_value(&base).expect("to_value");
    null_ref.as_object_mut().expect("obj").insert(
        "onchain_state_checks".to_string(),
        json!([{
            "chain_id": 1,
            "venue": "univ3:ethereum",
            "reorg_resync_count": 0,
            "window_drift_count": 0,
            "bloom_retry_timeouts": 0,
            "last_verified_block": 1,
            "chain_ref": null
        }]),
    );
    assert!(serde_json::from_value::<ExecutionQualityRollup>(null_ref).is_err());
}
