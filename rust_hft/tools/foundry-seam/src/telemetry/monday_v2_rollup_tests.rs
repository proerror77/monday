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
fn projects_trading_perf_strategy_perf_and_conditional_exec_health() {
    let clean = sample_rollup(false);
    let projected_clean = project_rollup_to_domain_records(&clean).expect("project clean");
    assert!(projected_clean.execution_health_observation.is_none());
    assert!(projected_clean.trading_performance_snapshot["snapshotId"]
        .as_str()
        .expect("snapshotId")
        .starts_with("src:exec-rollup:"));
    assert!(projected_clean.performance_observation["observationId"]
        .as_str()
        .expect("observationId")
        .starts_with("src:perf-obs:"));
    assert_eq!(
        projected_clean.performance_observation["strategyVersionRef"],
        "sv:strategy-b-gbdt-v2"
    );

    let anomalous = sample_rollup(true);
    let projected_anom = project_rollup_to_domain_records(&anomalous).expect("project anomalous");
    let health = projected_anom
        .execution_health_observation
        .expect("anomaly emits ExecutionHealthObservation");
    assert!(health["observationId"]
        .as_str()
        .expect("observationId")
        .starts_with("src:exec-health-rollup:"));
    assert!(health["orderAnomalies"]
        .as_str()
        .expect("orderAnomalies")
        .contains("post_only_reject_count=5"));
    assert!(health["orderAnomalies"]
        .as_str()
        .expect("orderAnomalies")
        .contains("cancel_race_fill_count=1"));

    // OMS reject escalation anomalies independently trigger ExecutionHealthObservation.
    let mut oms_anom = sample_rollup(false);
    oms_anom.oms_reject_escalation = Some(OmsRejectEscalation {
        cancel_rejected_count: 2,
        pending_fill_transitions: 1,
        expected_reject_cooldowns: 1,
        fatal_reject_halts: 1,
    });
    let oms_anom = oms_anom.finalize().expect("finalize oms");
    let projected_oms = project_rollup_to_domain_records(&oms_anom).expect("project oms");
    let oms_health = projected_oms
        .execution_health_observation
        .expect("oms escalation emits ExecutionHealthObservation");
    let order_anomalies = oms_health["orderAnomalies"]
        .as_str()
        .expect("orderAnomalies");
    assert!(order_anomalies.contains("cancel_rejected_count=2"));
    assert!(order_anomalies.contains("pending_fill_transitions=1"));
    assert!(order_anomalies.contains("expected_reject_cooldowns=1"));
    assert!(order_anomalies.contains("fatal_reject_halts=1"));

    // FillMarkoutsBps projects cleanly onto PerformanceObservation without mutating clean health.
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
    let projected_m = project_rollup_to_domain_records(&with_markouts).expect("project markouts");
    assert!(projected_m.execution_health_observation.is_none());
    assert_eq!(
        projected_m.performance_observation["fillMarkoutsBps"]["h16s"],
        "44.5"
    );
    assert_eq!(
        projected_m.performance_observation["fillMarkoutsBps"]["sample_count"],
        5
    );
    assert!(projected_m.performance_observation["executionQuality"]
        .as_str()
        .unwrap_or("")
        .contains("markout_bps=[0s:-5.5,1s:4.5,2s:14.5,4s:34.5,8s:-25.5,16s:44.5,n=5]"));

    // Clean onchain_state_checks project onto PerformanceObservation without health anomaly.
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
    let projected_oc =
        project_rollup_to_domain_records(&with_clean_onchain).expect("project clean onchain");
    assert!(projected_oc.execution_health_observation.is_none());
    assert_eq!(
        projected_oc.performance_observation["onchainStateChecks"][0]["chain_id"],
        137
    );

    // Faulted onchain_state_checks independently emit ExecutionHealthObservation.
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
    let projected_fault =
        project_rollup_to_domain_records(&with_fault_onchain).expect("project fault onchain");
    let fault_health = projected_fault
        .execution_health_observation
        .expect("onchain fault must emit ExecutionHealthObservation");
    let fault_str = fault_health["orderAnomalies"].as_str().unwrap_or("");
    assert!(fault_str.contains("onchain_reorg_resync_count=1"));
    assert!(fault_str.contains("onchain_window_drift_count=2"));
    assert!(fault_str.contains("onchain_bloom_retry_timeouts=3"));
}

#[test]
fn projection_rejects_unredacted_secrets_in_notes_fail_closed() {
    let mut leaky = sample_rollup(false);
    leaky.notes = Some(["leaked token ", "ghp_", "0123456789abcdefABCD"].concat());
    let finalized = leaky.finalize().expect("finalize");
    let err = project_rollup_to_domain_records(&finalized)
        .expect_err("unredacted secret must fail closed");
    assert!(matches!(err, SeamError::RedactionViolation(_)));
}
