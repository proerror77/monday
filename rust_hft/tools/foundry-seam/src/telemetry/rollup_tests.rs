use super::*;
use chrono::{DateTime, Utc};
use hft_governance_contracts::cold_telemetry::{
    ExecutionEnvironment, FillMarkoutsBps, OmsRejectEscalation, OnchainStateCheck,
    SelectivityCounters, EXECUTION_QUALITY_ROLLUP_SCHEMA_VERSION,
};

fn ts(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn sample_rollup(anomalous: bool) -> ExecutionQualityRollup {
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
            post_only_reject_count: if anomalous { 5 } else { 0 },
            cancel_race_fill_count: if anomalous { 1 } else { 0 },
            partial_fill_count: 3,
            burst_latency_applied_count: 0,
            missed_touch_queue_count: 0,
        },
        realized_half_spread_p50_bps: 1.8,
        realized_half_spread_p90_bps: 4.2,
        mean_net_bps: 6.4,
        max_drawdown_pct: 1.45,
        payload_digest: String::new(),
        fill_selectivity_gap_bps: Some(-1.1),
        evaluated_armed_signals: Some(64),
        missed_deep_wicks_count: if anomalous { Some(2) } else { None },
        top_symbol: Some("SOLUSDT".to_string()),
        top_symbol_share_pct: Some(22.2),
        questdb_table_ref: Some("questdb:monday_exec_fills_v1".to_string()),
        portfolio_snapshot_id: None,
        execution_receipt_ids: None,
        notes: Some("Clean cold rollup".to_string()),
        feed_validity_transitions: None,
        oms_reject_escalation: None,
        fill_markouts_bps: None,
        onchain_state_checks: None,
    }
    .finalize()
    .expect("finalize")
}

#[test]
fn projects_only_observed_performance_markouts_and_feed_health() {
    let clean = sample_rollup(false);
    let row = project_execution_telemetry(&clean).unwrap();
    assert_eq!(row["mandateRef"], "src:mandate:sv:strategy-b-gbdt-v2");
    assert_eq!(
        row["telemetryId"],
        format!(
            "rollup:src:mandate:sv:strategy-b-gbdt-v2:{}",
            &clean.payload_digest[..16]
        )
    );
    assert_eq!(row["evidenceDigest"], clean.payload_digest);
    assert_eq!(row["performance"]["tradeCount"], 18);
    assert_eq!(row["performance"]["meanNetBps"], 6.4);
    assert!(row.get("feedHealth").is_none());
    let anomalous = project_execution_telemetry(&sample_rollup(true)).unwrap();
    for projected in [&row, &anomalous] {
        assert!(projected["performance"].get("netReturnBps").is_none());
        assert!(projected.get("selectivity").is_none());
    }
    let mut oms_anom = sample_rollup(false);
    oms_anom.oms_reject_escalation = Some(OmsRejectEscalation {
        cancel_rejected_count: 2,
        pending_fill_transitions: 1,
        expected_reject_cooldowns: 1,
        fatal_reject_halts: 1,
    });
    let oms_anom = oms_anom.finalize().expect("finalize oms");
    let oms = project_execution_telemetry(&oms_anom).unwrap();
    assert_eq!(oms["feedHealth"]["omsExpectedRejects"], 1);
    assert_eq!(oms["feedHealth"]["omsFatalRejects"], 1);
    let mut with_markouts = sample_rollup(false);
    with_markouts.fill_markouts_bps = Some(FillMarkoutsBps {
        h0s: "-5.5".to_string(),
        h1s: "4.5".to_string(),
        h2s: "14.5".to_string(),
        h4s: "34.5".to_string(),
        h8s: "-25.5".to_string(),
        h16s: "44.5".to_string(),
        sample_count: 5,
    });
    let with_markouts = with_markouts.finalize().expect("finalize markouts");
    let row = project_execution_telemetry(&with_markouts).unwrap();
    assert_eq!(row["markouts"]["markout16sBps"], "44.5");
    assert_eq!(row["markouts"]["markout0sBps"], "-5.5");
    assert_eq!(row["markouts"]["sampleCount"], 5);
    let mut with_clean_onchain = sample_rollup(false);
    with_clean_onchain.onchain_state_checks = Some(vec![OnchainStateCheck {
        chain_id: 137,
        venue: "polymarket:polygon".to_string(),
        reorg_resync_count: 0,
        window_drift_count: 0,
        bloom_retry_timeouts: 0,
        last_verified_block: 65_123_456,
        chain_ref: None,
    }]);
    let with_clean_onchain = with_clean_onchain
        .finalize()
        .expect("finalize clean onchain");
    let row = project_execution_telemetry(&with_clean_onchain).unwrap();
    assert_eq!(row["feedHealth"]["onchainReorgCount"], 0);
    let mut with_fault_onchain = sample_rollup(false);
    with_fault_onchain.onchain_state_checks = Some(vec![OnchainStateCheck {
        chain_id: 1,
        venue: "univ3:ethereum".to_string(),
        reorg_resync_count: 1,
        window_drift_count: 2,
        bloom_retry_timeouts: 3,
        last_verified_block: 21_000_042,
        chain_ref: None,
    }]);
    let with_fault_onchain = with_fault_onchain
        .finalize()
        .expect("finalize fault onchain");
    let row = project_execution_telemetry(&with_fault_onchain).unwrap();
    assert_eq!(row["feedHealth"]["onchainReorgCount"], 1);
}

#[test]
fn projection_rejects_unredacted_secrets_in_notes_fail_closed() {
    let mut leaky = sample_rollup(false);
    leaky.notes = Some(["leaked token ", "ghp_", "0123456789abcdefABCD"].concat());
    let finalized = leaky.finalize().expect("finalize");
    let err =
        project_execution_telemetry(&finalized).expect_err("unredacted secret must fail closed");
    assert!(matches!(err, SeamError::RedactionViolation(_)));
}
