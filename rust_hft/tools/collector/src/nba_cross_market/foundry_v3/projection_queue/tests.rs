use super::*;
use crate::nba_cross_market::{
    l2_inplay_tape::NbaL2GameTapeRecord,
    ledger::{persist_scan_frame_and_ledger, StateDirWriterLock},
    model::GameScanReport,
    spec::NbaCrossMarketSpec,
};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const START: i64 = 1_798_060_800_000;

fn projection(at: i64) -> BuiltMondayV3Projection {
    let dir = tempdir().unwrap();
    let (frame, ledger, count) = persist_scan_frame_and_ledger(
        dir.path(),
        "2026-12-23",
        &NbaCrossMarketSpec::default(),
        Vec::new(),
        at,
    )
    .unwrap();
    let mut built = build_monday_v3_batches(&ProjectionBuildInput {
        options: ProjectionOptions {
            timeseries: true,
            ..Default::default()
        },
        frame: &frame,
        ledger: &ledger,
        frame_count: count,
        code_digest: &"c".repeat(64),
        now_utc_ms: at + 5_000,
        max_stale_ms: DEFAULT_MAX_STALE_MS,
    })
    .unwrap();
    built.ordered_batches = [
        "ExecutionVenueSource",
        "SettlementUnitSource",
        "MarketSource",
    ]
    .map(|source| StreamBatchSpec {
        source,
        rows: vec![json!({"key":"x","properties":{"status":"trading"}})],
    })
    .to_vec();
    built.relate_plans = vec![RelateTypePlan {
        domain: "Market",
        object_type: "Market",
        object_ids: vec![built.observed_iso.clone()],
        relation_names: None,
    }];
    built.time_series_points.push(TimeSeriesPointSpec {
        sync: "market-mid-price",
        datasource: "MarketSource",
        series_id: "x".to_owned(),
        ts: built.observed_iso.clone(),
        value: 0.5,
    });
    built
}

#[derive(Default)]
pub(in crate::nba_cross_market) struct Server {
    release: String,
    pub(in crate::nba_cross_market) submits: Vec<Value>,
    pub(in crate::nba_cross_market) records: Vec<Value>,
    releases: Vec<String>,
    switch_at: Option<usize>,
    pub(in crate::nba_cross_market) reject_at: Option<usize>,
    wrong_ontology: bool,
    slow_scan: bool,
    failed_game: Option<String>,
    stalled_game: Option<String>,
    triage_outages: usize,
    stall_triage: bool,
    wrong_triage_id: bool,
    triage_attempts: Vec<Value>,
    maker_steps: Vec<&'static str>,
    fail_validation: bool,
    pub(in crate::nba_cross_market) leg_outages: usize,
    switch_during_scan: bool,
    reads: Vec<usize>,
    scans: Vec<Value>,
    assessments: Vec<Value>,
    evaluations: Vec<Value>,
    triages: Vec<Value>,
    links: Vec<Value>,
    points: Vec<Value>,
    state: &'static str,
    lose_response: Option<usize>,
    lose_leg_response: bool,
    timeout_parent_status: bool,
    reject_legs: bool,
    supersede_parent: bool,
    missing_leg_proof: bool,
    wrong_id: bool,
    wrong_proof: bool,
}

impl Server {
    fn reply(&mut self, path: &str, body: Value) -> Option<Value> {
        match path {
            "/ontology/services/workbench_access" => {
                assert!(body["_organization"].is_string());
                assert_eq!(body["_ontology"], "MondayV3");
                Some(
                    json!({"ontology": if self.wrong_ontology {"Default"} else {"MondayV3"}, "release":self.release}),
                )
            }
            "/ontology/services/submit_stream_batch" => {
                self.submits.push(body.clone());
                if body["source"] == "OpportunityLegSource" {
                    self.maker_steps.push("submit legs");
                    if self.reject_legs {
                        return Some(
                            json!({"status":400,"code":"INVALID_INPUT","retryable":false,
                            "error":"Invalid request"}),
                        );
                    }
                }
                if body["source"] == "OpportunityLegSource" && self.leg_outages > 0 {
                    self.leg_outages -= 1;
                    return Some(json!({"status":503, "retryable":true}));
                }
                if self.reject_at == Some(self.records.len()) {
                    self.reject_at = None;
                    return Some(json!({"status":409, "code":"CONFLICT", "retryable":false,
                        "error":"A source transaction must contain each object once"}));
                }
                if self.switch_at == Some(self.records.len()) {
                    self.switch_at = None;
                    self.release = "b".repeat(64);
                }
                let id = self
                    .records
                    .iter()
                    .position(|r| r["batchId"] == body["batchId"])
                    .unwrap_or_else(|| {
                        self.records.push(body.clone());
                        self.releases.push(self.release.clone());
                        self.records.len() - 1
                    });
                assert_eq!(self.records[id], body);
                if body["source"] == "OpportunityLegSource" && self.lose_leg_response {
                    self.lose_leg_response = false;
                    return None;
                }
                if self.lose_response == Some(id) {
                    self.lose_response = None;
                    return None;
                }
                Some(json!({"batchId":body["batchId"],"id":id.to_string(),"offset":id+1}))
            }
            "/ontology/services/index_status" => {
                let id: usize = body["id"].as_str().unwrap().parse().unwrap();
                self.reads.push(id);
                assert_eq!(body["includeStream"], true);
                let batch = &self.records[id];
                if batch["source"] == "OpportunitySource" && self.timeout_parent_status {
                    self.timeout_parent_status = false;
                    return Some(json!({"status":504,"retryable":true}));
                }
                if batch["source"] == "OpportunitySource" && self.state == "applied" {
                    self.maker_steps.push("confirm parents");
                }
                let cursor = if self.supersede_parent && batch["source"] == "OpportunitySource" {
                    id + 2
                } else {
                    id + 1
                };
                let missing = self.wrong_proof
                    || (self.missing_leg_proof && batch["source"] == "OpportunityLegSource");
                Some(json!({
                    "id":if self.wrong_id {"wrong".to_owned()} else {id.to_string()},
                    "source":batch["source"],"stream":batch["stream"],"state":self.state,
                    "offset":(id+1).to_string(),"release":self.releases[id],"mode":"stream","digest":"d".repeat(64),
                    "applied_offset":cursor.to_string(),
                    "streamStatus":{"projectedAtCursor":{"offset":cursor.to_string(),
                        "observedAt": if missing { Value::Null } else {batch["observedAt"].clone()} }}
                }))
            }
            "/ontology/services/ingest_time_series_batch" => {
                let items = body["items"].as_array().unwrap();
                self.points.extend(items.iter().cloned());
                let receipts: Vec<_> = items
                    .iter()
                    .map(|pt| {
                        json!({
                    "sync":pt["sync"],"seriesId":pt["seriesId"],"written":1})
                    })
                    .collect();
                Some(json!({"items":receipts,"totalWritten":items.len()}))
            }
            "/ontology/actions" => {
                if body["action"] == "RecordOpportunityTriage" {
                    self.triage_attempts.push(body.clone());
                    if self.stall_triage {
                        return Some(json!({"stall":true}));
                    }
                    if self.triage_outages > 0 {
                        self.triage_outages -= 1;
                        return Some(json!({"status":503}));
                    }
                    if self.wrong_triage_id {
                        return Some(json!({"type":"Opportunity","id":"wrong"}));
                    }
                    self.maker_steps.push("triage");
                    self.triages.push(body["input"].clone());
                    return Some(body["input"]["opportunity"].clone());
                }
                assert_eq!(body["action"], "RelateV3DomainRecords");
                self.links.push(body["input"]["objectIds"][0].clone());
                Some(json!({"ok":true}))
            }
            "/ontology/functions" => {
                if self.switch_during_scan {
                    self.release = "b".repeat(64);
                }
                if body["function"] == "EvaluateSportsInPlayReversal" {
                    self.evaluations.push(body["input"].clone());
                    let game = body["input"]["underlying"]["id"].as_str().unwrap();
                    if self.failed_game.as_deref() == Some(game) {
                        return Some(json!({"status":503}));
                    }
                    if self.stalled_game.as_deref() == Some(game) {
                        return Some(json!({"stall":true}));
                    }
                    let quotes = self
                        .records
                        .iter()
                        .rev()
                        .find(|b| b["source"] == "MarketRegimeSource")
                        .unwrap();
                    assert_eq!(quotes["observedAt"], body["input"]["asOf"]);
                    assert!(quotes["rows"][0]["properties"]["bidPrice"].is_string());
                    return Some(json!({"assessments":self.assessments}));
                }
                if body["function"] == "ValidatePredictionOpportunityTriage" {
                    if self.fail_validation {
                        return Some(json!({"status":503}));
                    }
                    let recorded = self
                        .triages
                        .iter()
                        .rev()
                        .find(|t| t["opportunity"] == body["input"]["opportunity"])
                        .unwrap();
                    return Some(
                        json!({"valid":true,"recommendedDisposition":"shadow_candidate",
                        "opportunityId":recorded["opportunity"]["id"],"executable":false,
                        "riskState":recorded["riskState"],"rejectionReason":recorded["rejectionReason"],
                        "forecastAssessment":recorded["forecastAssessment"]}),
                    );
                }
                self.scans.push(body["input"]["asOf"].clone());
                Some(json!({"opportunities":[]}))
            }
            other => panic!("unexpected request {other}"),
        }
    }
}

pub(in crate::nba_cross_market) async fn loopback() -> (FoundryTargetConfig, Arc<Mutex<Server>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Arc::new(Mutex::new(Server {
        release: "a".repeat(64),
        state: "applied",
        ..Default::default()
    }));
    let shared = server.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let (path, body) = loop {
                if stream.read_buf(&mut request).await.unwrap() == 0 {
                    return;
                }
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let header = std::str::from_utf8(&request[..end]).unwrap();
                let path = header.split_whitespace().nth(1).unwrap();
                let len = header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map_or(0, |s| s.parse::<usize>().unwrap());
                let bytes = &request[end + 4..];
                if bytes.len() == len {
                    break (
                        path,
                        if len > 0 {
                            serde_json::from_slice(bytes).unwrap()
                        } else {
                            Value::Null
                        },
                    );
                }
            };
            let reply = shared.lock().unwrap().reply(path, body);
            if let Some(response) = reply {
                if response["stall"] == true {
                    // Keep only this request open until the client cancels it.
                    tokio::spawn(async move {
                        let _ = stream.read_u8().await;
                    });
                    continue;
                }
                if path == "/ontology/functions" && shared.lock().unwrap().slow_scan {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let status = response["status"].as_u64().unwrap_or(200);
                let text = response.to_string();
                let message = format!("HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",text.len());
                let _ = stream.write_all(message.as_bytes()).await;
            }
        }
    });
    (
        FoundryTargetConfig {
            foundry_url: format!("http://{address}"),
            bearer_token: "never-persist".into(),
            organization: "monday".into(),
            ontology: "MondayV3".into(),
        },
        server,
    )
}

async fn push(
    cfg: &FoundryTargetConfig,
    dir: &Path,
    built: &BuiltMondayV3Projection,
) -> Result<FoundryPushReceipt> {
    push_cached(cfg, dir, built, None).await
}

async fn push_cached(
    cfg: &FoundryTargetConfig,
    dir: &Path,
    built: &BuiltMondayV3Projection,
    cache: Option<&mut RelatePlanCache>,
) -> Result<FoundryPushReceipt> {
    // Reopen the state lock each time so no in-memory cache can hide a lost checkpoint.
    let writer = StateDirWriterLock::try_acquire(dir)?;
    let at = DateTime::parse_from_rfc3339(&built.observed_iso)?.timestamp_millis();
    push_projection_to_foundry_locked(
        cfg,
        built,
        Some(&writer),
        cache,
        at,
        tokio::time::Instant::now() + Duration::from_secs(10),
    )
    .await
}

#[tokio::test]
async fn pending_restart_reconciles_original_ids_and_only_reasons_on_current_frame() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let old = projection(START);
    let fresh = projection(START + 180_000);
    server.lock().unwrap().state = "pending";
    // Interrupt the poll loop during backoff, after its identity has been checkpointed.
    tokio::select! {
        result = push(&cfg,dir.path(),&old) => panic!("unexpected completion {result:?}"),
        _ = async {
            while server.lock().unwrap().reads.len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }
    {
        let mut service = server.lock().unwrap();
        assert_eq!(service.reads, vec![0; 2]);
        assert_eq!(service.submits.len(), 3);
        assert!(service.scans.is_empty() && service.points.is_empty());
        service.state = "applied";
    }
    let receipt = push(&cfg, dir.path(), &fresh).await.unwrap();
    assert!(receipt.submitted_batches.is_empty());
    let service = server.lock().unwrap();
    assert_eq!(&service.reads[2..], &[0, 1, 2]);
    assert_eq!(
        service.links,
        vec![json!(old.observed_iso), json!(fresh.observed_iso)]
    );
    assert_eq!(service.scans, vec![json!(fresh.observed_iso)]);
    assert_eq!(service.submits.len(), 3);
    assert_eq!(service.points.len(), 2);
    assert_eq!(
        service.points[0]["points"][0]["observedAt"],
        old.observed_iso
    );
    assert_eq!(service.submits[0]["observedAt"], old.observed_iso);
}

#[tokio::test]
async fn partial_submit_recovers_lost_response_without_resending_known_ids() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().lose_response = Some(1);
    assert!(push(&cfg, dir.path(), &projection(START)).await.is_err());
    for item in fs::read_dir(dir.path()).unwrap() {
        assert!(!fs::read_to_string(item.unwrap().path())
            .unwrap()
            .contains(&cfg.bearer_token));
    }
    let fresh = projection(START + 180_000);
    push(&cfg, dir.path(), &fresh).await.unwrap();
    let service = server.lock().unwrap();
    assert_eq!(service.submits[1], service.submits[2]);
    assert_eq!(service.submits.len(), 6);
    assert_eq!(service.records.len(), 5);
    assert_eq!(service.reads, vec![0, 1, 2, 3, 4]);
    assert_eq!(service.scans, vec![json!(fresh.observed_iso)]);
    assert_eq!(service.points.len(), 1);
}

#[tokio::test]
async fn static_skip_requires_confirmed_content_same_target_release_and_fresh_clock() {
    let (mut cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let first = projection(START);
    push(&cfg, dir.path(), &first).await.unwrap();
    let mut changed = projection(START + 1000);
    changed.ordered_batches[0].rows[0]["key"] = json!("other");
    let receipt = push(&cfg, dir.path(), &changed).await.unwrap();
    assert_eq!(receipt.submitted_batches.len(), 1);
    assert_eq!(receipt.submitted_batches[0].source, "ExecutionVenueSource");
    for (at, expected) in [
        (START - 10, 3),
        (START + RelatePlanCache::DEFAULT_TTL_MS, 2),
    ] {
        assert_eq!(
            push(&cfg, dir.path(), &projection(at))
                .await
                .unwrap()
                .submitted_batches
                .len(),
            expected
        );
    }
    server.lock().unwrap().release = "b".repeat(64);
    let at = START + RelatePlanCache::DEFAULT_TTL_MS + 1000;
    assert_eq!(
        push(&cfg, dir.path(), &projection(at))
            .await
            .unwrap()
            .submitted_batches
            .len(),
        3
    );
    cfg.organization = "other".to_owned();
    assert_eq!(
        push(&cfg, dir.path(), &projection(at + 1))
            .await
            .unwrap()
            .submitted_batches
            .len(),
        3
    );
}

#[tokio::test]
async fn failed_or_mismatched_receipt_never_unlocks_decisions_or_new_admission() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().state = "failed";
    assert!(push(&cfg, dir.path(), &projection(START)).await.is_err());
    {
        let mut service = server.lock().unwrap();
        service.state = "applied";
        service.wrong_id = true;
    }
    assert!(push(&cfg, dir.path(), &projection(START + 1))
        .await
        .is_err());
    {
        let mut service = server.lock().unwrap();
        service.wrong_id = false;
        service.wrong_proof = true;
    }
    assert!(push(&cfg, dir.path(), &projection(START + 2))
        .await
        .is_err());
    let service = server.lock().unwrap();
    assert_eq!(service.submits.len(), 3);
    assert!(service.scans.is_empty() && service.points.is_empty());
}

#[tokio::test]
async fn conflicting_market_points_are_rejected_before_any_submission() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let mut built = projection(START);
    let mut conflicting = built.time_series_points[0].clone();
    conflicting.value = 0.7;
    built.time_series_points.push(conflicting);
    let error = push(&cfg, dir.path(), &built).await.unwrap_err();
    assert!(error.to_string().contains("ambiguous"));
    let service = server.lock().unwrap();
    assert!(service.submits.is_empty() && service.points.is_empty() && service.scans.is_empty());
}

#[tokio::test]
async fn scoped_release_rollover_retires_verified_mixed_wave_and_rebuilds_static_rows() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().wrong_ontology = true;
    assert!(push(&cfg, dir.path(), &projection(START)).await.is_err());
    {
        let mut service = server.lock().unwrap();
        assert!(service.submits.is_empty());
        service.wrong_ontology = false;
        service.switch_at = Some(1);
    }
    let err = push(&cfg, dir.path(), &projection(START + 1))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("publication changed"), "{err:?}");
    {
        let service = server.lock().unwrap();
        assert!(service.links.is_empty() && service.scans.is_empty() && service.points.is_empty());
        assert_eq!(service.reads, vec![0, 1, 2]);
    }
    let fresh = projection(START + 2);
    let result = push(&cfg, dir.path(), &fresh).await.unwrap();
    assert_eq!(result.submitted_batches.len(), 3);
    assert_eq!(
        server.lock().unwrap().scans,
        vec![json!(fresh.observed_iso)]
    );
}

#[tokio::test]
async fn explicit_validation_rejection_drains_prefix_but_never_retries_bad_input() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().reject_at = Some(1);
    let old = projection(START);
    assert!(push(&cfg, dir.path(), &old).await.is_err());
    let fresh = projection(START + 1);
    push(&cfg, dir.path(), &fresh).await.unwrap();
    let service = server.lock().unwrap();
    assert_eq!(service.reads, vec![0, 1, 2, 3]);
    assert_eq!(service.submits.len(), 5);
    assert_eq!(service.submits[2]["observedAt"], fresh.observed_iso);
    assert_eq!(service.links, vec![json!(fresh.observed_iso)]);
    assert!(fs::read_dir(dir.path())
        .unwrap()
        .any(|entry| fs::read_to_string(entry.unwrap().path())
            .unwrap()
            .contains("duplicate object")));
    assert!(submission_rejection(
        500,
        r#"{"status":500,"code":"INVALID_INPUT","retryable":false,"error":"Invalid request"}"#
    )
    .is_none());
}

#[tokio::test]
async fn slow_acquisition_preserves_facts_but_late_reasoning_never_returns_a_decision() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let writer = StateDirWriterLock::try_acquire(dir.path()).unwrap();
    let expired = tokio::time::Instant::now() - Duration::from_secs(1);
    let result = push_projection_to_foundry_locked(
        &cfg,
        &projection(START),
        Some(&writer),
        None,
        START,
        expired,
    )
    .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("decision deadline"));
    {
        let mut service = server.lock().unwrap();
        assert_eq!(service.points.len(), 1);
        assert_eq!(service.links.len(), 1);
        assert!(service.scans.is_empty());
        service.slow_scan = true;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let err = push_projection_to_foundry_locked(
        &cfg,
        &projection(START + 1),
        Some(&writer),
        None,
        START + 1,
        deadline,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("reasoning exceeded"), "{err:?}");
    assert_eq!(server.lock().unwrap().scans.len(), 1);
}

#[tokio::test]
async fn two_quotes_for_one_market_key_do_not_silently_replace_each_other() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let mut built = projection(START);
    built.ordered_batches[2].rows = vec![
        json!({"key":"x","properties":{"status":"trading","bid":0.41}}),
        json!({"key":"x","properties":{"status":"trading","bid":0.43}}),
    ];
    let err = push(&cfg, dir.path(), &built).await.unwrap_err();
    assert!(err.to_string().contains("ambiguous NBA object key"));
    assert!(server.lock().unwrap().submits.is_empty());
}

#[tokio::test]
async fn release_switch_during_reasoning_invalidates_decisions_and_static_proofs() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().switch_during_scan = true;
    let err = push(&cfg, dir.path(), &projection(START))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("release changed during NBA reasoning"),
        "{err:?}"
    );
    let fresh = push(&cfg, dir.path(), &projection(START + 1))
        .await
        .unwrap();
    assert_eq!(fresh.submitted_batches.len(), 3);
    assert_eq!(server.lock().unwrap().scans.len(), 2);
}

#[test]
fn only_the_explicit_gateway_size_rejection_is_a_known_413() {
    let mut error = json!({"status":413,"code":"LIMIT_EXCEEDED","error":"Request body is too large","retryable":false});
    assert!(submission_rejection(413, &error.to_string()).is_some());
    assert!(submission_rejection(502, &error.to_string()).is_none());
    error["error"] = json!("proxy unavailable");
    assert!(submission_rejection(413, &error.to_string()).is_none());
}

#[tokio::test]
async fn only_new_objects_and_status_or_regime_changes_cross_the_stream() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let frame = |at| {
        let mut built = projection(at);
        built.options = ProjectionOptions::default();
        for (source, properties) in [
            ("UnderlyingSource", json!({"symbol":"game"})),
            ("InstrumentSource", json!({"status":"trading"})),
            (
                "MarketRegimeSource",
                json!({"regimeState":"normal","knownAt":at}),
            ),
        ] {
            built.ordered_batches.push(StreamBatchSpec {
                source,
                rows: vec![json!({"key":"x","properties":properties})],
            });
        }
        built
    };
    let first = push(&cfg, dir.path(), &frame(START)).await.unwrap();
    assert_eq!(first.submitted_batches.len(), 6);
    assert_eq!(first.time_series_ingested, 0);
    let second = push(&cfg, dir.path(), &frame(START + 60_000))
        .await
        .unwrap();
    assert!(second.submitted_batches.is_empty());
    assert!(server.lock().unwrap().points.is_empty());

    let mut changed = frame(START + 120_000);
    changed.ordered_batches[2]
        .rows
        .push(json!({"key":"new","properties":{"status":"trading"}}));
    changed.ordered_batches[5].rows[0]["properties"]["regimeState"] = json!("illiquid");
    let submitted = push(&cfg, dir.path(), &changed)
        .await
        .unwrap()
        .submitted_batches;
    assert_eq!(submitted.len(), 2);
    assert_eq!(submitted[0].source, "MarketSource");
    assert_eq!(submitted[0].row_count, 1);
    assert_eq!(server.lock().unwrap().records[6]["rows"][0]["key"], "new");
    assert_eq!(submitted[1].source, "MarketRegimeSource");

    let mut halted = frame(START + 180_000);
    halted.options = ProjectionOptions {
        timeseries: true,
        event_checkpoints: true,
        ..Default::default()
    };
    halted.ordered_batches[2].rows[0]["properties"]["status"] = json!("halted");
    halted.ordered_batches[3].rows[0]["properties"]["eventCheckpoint"] =
        json!({"knownAt":halted.observed_iso});
    let receipt = push(&cfg, dir.path(), &halted).await.unwrap();
    assert_eq!(receipt.time_series_ingested, 1);
    assert_eq!(server.lock().unwrap().points.len(), 1);
    let sources: Vec<_> = receipt
        .submitted_batches
        .iter()
        .map(|b| b.source.as_str())
        .collect();
    assert_eq!(
        sources,
        ["MarketSource", "UnderlyingSource", "MarketRegimeSource"]
    );
    let resumed = push(&cfg, dir.path(), &frame(START + 240_000))
        .await
        .unwrap();
    assert_eq!(resumed.submitted_batches.len(), 1);
    assert_eq!(resumed.submitted_batches[0].source, "MarketSource");
}

#[tokio::test]
async fn restart_without_timeseries_does_not_replay_pending_points() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    server.lock().unwrap().wrong_id = true;
    assert!(push(&cfg, dir.path(), &projection(START)).await.is_err());
    server.lock().unwrap().wrong_id = false;
    let mut fresh = projection(START + 60_000);
    fresh.options.timeseries = false;
    assert_eq!(
        push(&cfg, dir.path(), &fresh)
            .await
            .unwrap()
            .time_series_ingested,
        0
    );
    assert!(server.lock().unwrap().points.is_empty());
}

#[tokio::test]
async fn disabled_debug_quotes_cannot_be_replayed_as_a_new_write() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let mut debug = projection(START);
    debug.options.market_quotes = true;
    debug.ordered_batches.push(StreamBatchSpec {
        source: "MarketRegimeSource",
        rows: vec![json!({"key":"regime","properties":{"regimeState":"normal","bidPrice":"0.49"}})],
    });
    server.lock().unwrap().lose_response = Some(3);
    assert!(push(&cfg, dir.path(), &debug).await.is_err());
    let mut fresh = projection(START + 60_000);
    let err = push(&cfg, dir.path(), &fresh).await.unwrap_err();
    assert!(err.to_string().contains("inspect checkpoint"));
    assert_eq!(server.lock().unwrap().submits.len(), 4);
    fresh.options.market_quotes = true;
    push(&cfg, dir.path(), &fresh).await.unwrap();
    let service = server.lock().unwrap();
    assert_eq!(service.submits[3], service.submits[4]);
}

fn candidate_frame(at: i64, actionable: bool) -> BuiltMondayV3Projection {
    let mut built = projection(at);
    built.options = ProjectionOptions::default();
    for (source, rows) in [
        (
            "MarketRegimeSource",
            vec![
                json!({"key":"reg","properties":{"marketRef":"x","regimeState":"normal","knownAt":at}}),
                json!({"key":"other","properties":{"marketRef":"unused","regimeState":"normal","knownAt":at}}),
            ],
        ),
        (
            "OpportunitySource",
            vec![json!({"key":"src:opp:nba:one","properties":{
                "isBenchmark":false,"riskState":"bounded","rejectionReason":"none","executable":false
            }})],
        ),
        (
            "OpportunityLegSource",
            vec![json!({"key":"src:oppleg:nba:one:0","properties":{
                "opportunityRef":"src:opp:nba:one","marketRef":"x"
            }})],
        ),
    ] {
        built.ordered_batches.push(StreamBatchSpec {
            source,
            rows: if actionable || source == "MarketRegimeSource" {
                rows
            } else {
                vec![]
            },
        });
    }
    built
}

#[tokio::test]
async fn rejected_frame_deletes_confirmed_legs_and_parent_once_after_restart() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    push(&cfg, dir.path(), &candidate_frame(START, true))
        .await
        .unwrap();
    let count = server.lock().unwrap().records.len();
    server.lock().unwrap().lose_response = Some(count);
    assert!(
        push(&cfg, dir.path(), &candidate_frame(START + 1000, false))
            .await
            .is_err()
    );
    push(&cfg, dir.path(), &candidate_frame(START + 2000, false))
        .await
        .unwrap();
    let receipt = push(&cfg, dir.path(), &candidate_frame(START + 3000, false))
        .await
        .unwrap();
    assert!(receipt.submitted_batches.is_empty());
    let service = server.lock().unwrap();
    let removals: Vec<_> = service.records[count..]
        .iter()
        .filter(|b| b["deleted"] != json!([]))
        .collect();
    assert_eq!(removals.len(), 2);
    for (source, key) in [
        ("OpportunityLegSource", "src:oppleg:nba:one:0"),
        ("OpportunitySource", "src:opp:nba:one"),
    ] {
        let batch = removals.iter().find(|b| b["source"] == source).unwrap();
        assert_eq!(batch["deleted"], json!([key]));
        assert_eq!(batch["rows"], json!([]));
    }
}

#[tokio::test]
async fn static_market_metadata_and_actionable_regime_freshness_are_independent() {
    let (cfg, server) = loopback().await;
    let dir = tempdir().unwrap();
    let frame = |at, token: &str, active| {
        let mut built = candidate_frame(at, active);
        built.ordered_batches[2].rows[0]["properties"]["poolId"] = json!(token);
        built
    };
    push(&cfg, dir.path(), &frame(START, "old", false))
        .await
        .unwrap();
    let changed = push(&cfg, dir.path(), &frame(START + 1000, "new", false))
        .await
        .unwrap();
    assert_eq!(changed.submitted_batches.len(), 1);
    assert_eq!(changed.submitted_batches[0].source, "MarketSource");
    // The gateway can acknowledge an older observation without replacing its current value.
    let older = push(&cfg, dir.path(), &frame(START + 500, "old", false))
        .await
        .unwrap();
    assert_eq!(older.submitted_batches[0].source, "MarketSource");
    let unchanged = push(&cfg, dir.path(), &frame(START + 2000, "new", false))
        .await
        .unwrap();
    assert!(unchanged.submitted_batches.is_empty());
    let late = START + 31 * 60 * 1000;
    let idle = push(&cfg, dir.path(), &frame(late, "new", false))
        .await
        .unwrap();
    assert!(!idle
        .submitted_batches
        .iter()
        .any(|b| b.source == "MarketRegimeSource"));
    let count = server.lock().unwrap().records.len();
    push(&cfg, dir.path(), &frame(late + 1, "new", true))
        .await
        .unwrap();
    let service = server.lock().unwrap();
    let refresh = service.records[count..]
        .iter()
        .find(|b| b["source"] == "MarketRegimeSource")
        .unwrap();
    assert_eq!(refresh["rows"].as_array().unwrap().len(), 1);
    assert_eq!(refresh["rows"][0]["key"], "reg");
}

fn end_q3_game(
    time: i64,
    margin: f64,
    with_kalshi: bool,
    away: &str,
    home: &str,
) -> Result<(GameScanReport, NbaL2GameTapeRecord)> {
    use crate::nba_cross_market::{
        inplay_ontology::{
            build_event_checkpoint_for_game, BuildEventCheckpointInput, InPlayPlayerSubgraph,
            TeamPitQ4Prior,
        },
        market_data::{
            BookLevel, EspnGameAnchor, EspnLiveGameStatus, KalshiNbaGame, OutcomeOrderBook,
            PolymarketNbaGame,
        },
        model::{evaluate_aligned_game, AlignedGameInput},
    };
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let spec = NbaCrossMarketSpec::default();
    let book = |tok: &str, bid, ask| {
        OutcomeOrderBook::from_unsorted_levels(
            tok,
            vec![BookLevel {
                price: bid,
                size_shares: 500.0,
            }],
            vec![BookLevel {
                price: ask,
                size_shares: 500.0,
            }],
        )
    };
    let away_token = away.to_ascii_lowercase();
    let home_token = home.to_ascii_lowercase();
    let poly = PolymarketNbaGame {
        date_iso: "2026-12-23".into(),
        away_team: away.into(),
        home_team: home.into(),
        slug: format!("nba-{away}-{home}-2026-12-23").to_ascii_lowercase(),
        title: format!("{away} @ {home}"),
        description: "Official final score including overtime.".into(),
        volume_24h_usd: Some(25_000.0),
        start_time_utc_ms: Some(at - 5_400_000),
        poly_venue_settled: false,
        poly_accepting_orders: true,
        away_token_id: away_token.clone(),
        home_token_id: home_token.clone(),
        away_book: book(&away_token, 0.37, 0.38),
        home_book: book(&home_token, 0.62, 0.63),
    };
    let espn = EspnGameAnchor {
        away_team: away.into(),
        home_team: home.into(),
        state: "in".into(),
        tipoff_utc_ms: poly.start_time_utc_ms,
        live_status: Some(EspnLiveGameStatus {
            period: Some(3),
            clock_secs: Some(0.0),
            display_clock: Some("0.0".into()),
            status_name: "STATUS_END_PERIOD".into(),
            status_detail: "End of 3rd".into(),
            away_score: Some(76),
            home_score: Some(82),
        }),
        ..Default::default()
    };
    let kalshi = with_kalshi.then(|| KalshiNbaGame {
        event_ticker: format!("KXNBAGAME-26DEC23{away}{home}"),
        away_team: poly.away_team.clone(),
        home_team: poly.home_team.clone(),
        away_mid: Some(0.39),
        home_mid: Some(0.61),
        away_rules_text: Some(poly.description.clone()),
        home_rules_text: Some(poly.description.clone()),
    });
    let mut game = evaluate_aligned_game(
        &AlignedGameInput {
            poly: &poly,
            kalshi: kalshi.as_ref(),
            espn: Some(&espn),
            away_out_count: Some(0),
            home_out_count: Some(0),
            existing_filled_game_usd: 0.0,
            existing_away_filled_usd: 0.0,
            existing_home_filled_usd: 0.0,
            existing_away_open_usd: 0.0,
            existing_home_open_usd: 0.0,
            now_utc_ms: time,
        },
        &spec,
    );
    assert_eq!(game.clock_window, ClockSafetyWindow::InPlayLive);
    assert_eq!(game.away_report.action, ExecutionAction::NoTrade);
    assert_eq!(game.away_report.recommended_usd, 0.0);
    let cp = build_event_checkpoint_for_game(&BuildEventCheckpointInput {
        away_team: &game.away_team,
        home_team: &game.home_team,
        clock_window: game.clock_window,
        poly_venue_settled: game.poly_venue_settled,
        espn: Some(&espn),
        inplay_subgraph: Some(&InPlayPlayerSubgraph {
            q3_end_confirmed: true,
            max_period_seen: 3,
            away_score: 76,
            home_score: 82,
            score_diff: -6,
            ..Default::default()
        }),
        pit_priors_verified: true,
        away_prior: Some(&TeamPitQ4Prior {
            prior_games: 8,
            q4_margin_shrunk: margin,
            is_b2b: false,
        }),
        home_prior: None,
        observed_iso: &utc_ms_to_rfc3339_millis(time)?,
    });
    assert_eq!(cp.window_regime, "quiescent_safe");
    game.event_checkpoint = Some(cp);
    let record = NbaL2GameTapeRecord::build(
        &poly,
        kalshi.as_ref(),
        Some(&espn),
        time,
        spec.tipoff_freeze_seconds,
        5,
    );
    Ok((game, record))
}

fn build_q3_frame(
    dir: &Path,
    time: i64,
    options: ProjectionOptions,
    games: Vec<GameScanReport>,
) -> Result<BuiltMondayV3Projection> {
    let spec = NbaCrossMarketSpec::default();
    let (frame, ledger, count) =
        persist_scan_frame_and_ledger(dir, "2026-12-23", &spec, games, time)?;
    build_monday_v3_batches(&ProjectionBuildInput {
        options,
        frame: &frame,
        ledger: &ledger,
        frame_count: count,
        code_digest: &"c".repeat(64),
        now_utc_ms: time,
        max_stale_ms: DEFAULT_MAX_STALE_MS,
    })
}

fn end_q3_frame(
    dir: &Path,
    time: i64,
    options: ProjectionOptions,
    margin: f64,
    with_kalshi: bool,
) -> Result<(BuiltMondayV3Projection, NbaL2GameTapeRecord)> {
    let (game, record) = end_q3_game(time, margin, with_kalshi, "BOS", "NYK")?;
    let built = build_q3_frame(dir, time, options, vec![game])?;
    Ok((built, record))
}

fn maker_assessment(frame: &BuiltMondayV3Projection, team: &str) -> Value {
    let candidate = frame
        .dead_ball_candidates
        .iter()
        .find(|c| c.team == team)
        .unwrap();
    // MondayV3 3.20.3 EvaluateSportsInPlayReversal result for this Q3 context and book.
    json!({
        "underlyingId":candidate.underlying,"instrumentId":candidate.instrument,
        "executionMarketId":candidate.markets[0],
        "outcomeCode":team,"polyBid":0.37,"polyAsk":0.38,"makerBidQuote":0.37,"netMakerEdgeBps":437.85,
        "recommendedUsd":86.88,"riskState":"bounded","rejectionReason":"none","executable":false,
        "forecastAssessment":{"domainArchetype":"sports_inplay","modelId":"monday.nba_q4_ontology_l2_model.v2",
            "modelArtifactDigest":"a9c50522057d1efc25ef4d3b423e8f679582767017e5e3b0e59145879a5ed4e9",
            "marketAnchorProb":0.375,"posteriorProb":0.413785,"uncertaintyProb":0.039401,"posteriorShiftBps":387.85,
            "windowRegime":"quiescent_safe","invalidationShockVeto":false,"recommendedExecutionTier":"maker_zero_fee_bid",
            "cancelBeforeLiveResume":true,"causalSummary":format!("[END_Q3|{team}] q4MarginDiff=2 b2bDiff=0 lateQ3RestDiff=0 oppFoul4PlusDiff=0 dead_ball_zero_fee_maker_net_bps=437.85"),
            "assessedAt":frame.observed_iso}
    })
}

fn two_q3_makers(dir: &Path, at: i64, server: &Mutex<Server>) -> Result<BuiltMondayV3Projection> {
    let (bos, _) = end_q3_game(at, 2.0, false, "BOS", "NYK")?;
    let (lal, _) = end_q3_game(at, 2.0, false, "LAL", "SAC")?;
    let frame = build_q3_frame(dir, at, DEAD_BALL_OPTIONS, vec![bos, lal])?;
    server.lock().unwrap().assessments = vec![
        maker_assessment(&frame, "BOS"),
        maker_assessment(&frame, "LAL"),
    ];
    Ok(frame)
}

#[tokio::test]
async fn mixed_q3_failure_cannot_publish_new_legs_with_old_triage() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let first = two_q3_makers(dir.path(), at, &server)?;
    assert_eq!(
        push(&cfg, dir.path(), &first)
            .await?
            .ontology_inplay_decisions
            .len(),
        2
    );
    let next = two_q3_makers(dir.path(), at + 1000, &server)?;
    let failed = maker_assessment(&next, "LAL")["underlyingId"]
        .as_str()
        .unwrap()
        .to_owned();
    server.lock().unwrap().failed_game = Some(failed.clone());
    let err = push(&cfg, dir.path(), &next).await.unwrap_err();
    assert!(err.to_string().contains(&failed));
    let service = server.lock().unwrap();
    assert_eq!(service.evaluations.len(), 4);
    assert_eq!(service.triages.len(), 2);
    for source in ["OpportunitySource", "OpportunityLegSource"] {
        assert!(!service
            .records
            .iter()
            .any(|b| b["source"] == source && b["observedAt"] == next.observed_iso));
    }
    Ok(())
}

fn checkpoint(dir: &Path) -> Result<Value> {
    let entry = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("nba-projection-")
        })
        .context("missing NBA projection checkpoint")?;
    Ok(serde_json::from_slice(&fs::read(entry.path())?)?)
}

#[tokio::test]
async fn lost_q3_leg_receipt_survives_missing_or_superseded_parent_proof() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let frame = two_q3_makers(dir.path(), at, &server)?;
    server.lock().unwrap().lose_leg_response = true;
    let err = push(&cfg, dir.path(), &frame).await.unwrap_err();
    assert!(format!("{err:#}").contains("OpportunityLegSource"));
    let original = server.lock().unwrap().records.last().unwrap().clone();
    assert_eq!(original["source"], "OpportunityLegSource");
    let mut fresh = candidate_frame(at + 1000, false);
    fresh.options = DEAD_BALL_OPTIONS;
    for superseded in [false, true] {
        {
            let mut service = server.lock().unwrap();
            service.wrong_proof = !superseded;
            service.supersede_parent = superseded;
        }
        assert!(push(&cfg, dir.path(), &fresh).await.is_err());
        let pending = &checkpoint(dir.path())?["pending"];
        assert_eq!(pending["hash"], frame.frame_sha256);
        assert_eq!(pending["batches"][0]["stage"], "Confirmed");
        assert_eq!(pending["batches"][1]["stage"], "AttemptedUnverified");
        assert_eq!(pending["batches"][1]["rows"], original["rows"]);
        assert_eq!(server.lock().unwrap().submits.last(), Some(&original));
    }
    // A rejection of a replay cannot disprove the original admission.
    {
        let mut service = server.lock().unwrap();
        service.supersede_parent = false;
        service.reject_legs = true;
    }
    assert!(push(&cfg, dir.path(), &fresh).await.is_err());
    assert_eq!(
        checkpoint(dir.path())?["pending"]["batches"][1]["stage"],
        "AttemptedUnverified"
    );
    {
        let mut service = server.lock().unwrap();
        service.reject_legs = false;
        service.missing_leg_proof = true;
    }
    assert!(push(&cfg, dir.path(), &fresh).await.is_err());
    let received = &checkpoint(dir.path())?["pending"]["batches"][1];
    assert!(received["tx"]["id"].is_string());
    assert_eq!(received["stage"], "AttemptedUnverified");
    server.lock().unwrap().missing_leg_proof = false;
    push(&cfg, dir.path(), &fresh).await?;
    assert!(checkpoint(dir.path())?["pending"].is_null());
    let service = server.lock().unwrap();
    let legs: Vec<_> = service
        .submits
        .iter()
        .filter(|b| b["source"] == "OpportunityLegSource")
        .collect();
    assert_eq!(legs.len(), 4);
    assert!(legs[..3].iter().all(|b| **b == original));
    assert_eq!(
        legs[3]["deleted"],
        json!(row_keys(original["rows"].as_array().unwrap())?)
    );
    assert_eq!(service.scans, [json!(fresh.observed_iso)]);
    Ok(())
}

#[test]
fn missing_batch_stage_never_proves_an_intent_was_unsent() -> Result<()> {
    let legacy: Batch = serde_json::from_value(json!({
        "source":"OpportunityLegSource", "rows":[], "tx":null
    }))?;
    assert!(legacy.stage == BatchStage::AttemptedUnverified);
    Ok(())
}

#[tokio::test]
async fn known_q3_parent_recovers_read_only_after_index_timeout() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    for (rollover, opted_in) in [(true, false), (false, false), (true, true)] {
        let dir = tempdir()?;
        let (cfg, server) = loopback().await;
        let frame = two_q3_makers(dir.path(), at, &server)?;
        server.lock().unwrap().timeout_parent_status = true;
        let err = push(&cfg, dir.path(), &frame).await.unwrap_err();
        assert!(format!("{err:#}").contains("HTTP 504"), "{err:#}");
        let before = checkpoint(dir.path())?;
        let batches = &before["pending"]["batches"];
        let parent = &batches[0];
        assert_eq!(parent["stage"], "AttemptedUnverified");
        let id: usize = parent["tx"]["id"].as_str().unwrap().parse()?;
        assert!(parent["tx"]["digest"].is_null());
        assert_eq!(batches[1]["stage"], "NotSubmitted");
        assert!(before["active"]["OpportunitySource"].is_null());
        let (reads, submits) = {
            let mut service = server.lock().unwrap();
            if rollover {
                service.release = "b".repeat(64);
            }
            (service.reads.len(), service.submits.len())
        };
        let mut fresh = projection(at + 1000);
        fresh.options = if opted_in {
            DEAD_BALL_OPTIONS
        } else {
            ProjectionOptions::default()
        };
        push(&cfg, dir.path(), &fresh).await?;
        let after = checkpoint(dir.path())?;
        assert!(after["pending"].is_null());
        let mut keys = row_keys(parent["rows"].as_array().unwrap())?;
        keys.sort();
        assert_eq!(after["active"]["OpportunitySource"], json!([keys, at]));
        assert!(after["active"]["OpportunityLegSource"].is_null());
        let service = server.lock().unwrap();
        assert_eq!(service.reads[reads], id);
        assert_eq!(service.maker_steps, ["confirm parents"]);
        assert!(service.triage_attempts.is_empty());
        assert!(service.submits[submits..]
            .iter()
            .all(|b| b["observedAt"] == fresh.observed_iso));
        assert_eq!(service.scans, [json!(fresh.observed_iso)]);
    }
    Ok(())
}

#[tokio::test]
async fn idless_q3_parent_stays_pending_across_release_change() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let frame = two_q3_makers(dir.path(), at, &server)?;
    let parent_id = Journal::default().plan(&frame, at, Wave::Facts)?.len();
    server.lock().unwrap().lose_response = Some(parent_id);
    assert!(push(&cfg, dir.path(), &frame).await.is_err());
    let before = checkpoint(dir.path())?;
    let parent = &before["pending"]["batches"][0];
    assert_eq!(parent["source"], "OpportunitySource");
    assert_eq!(parent["stage"], "AttemptedUnverified");
    assert!(parent["tx"].is_null());
    server.lock().unwrap().release = "b".repeat(64);
    let mut fresh = projection(at + 1000);
    fresh.options = ProjectionOptions::default();
    assert!(push(&cfg, dir.path(), &fresh).await.is_err());
    assert_eq!(checkpoint(dir.path())?["pending"], before["pending"]);
    let service = server.lock().unwrap();
    assert_eq!(service.submits.len(), parent_id + 1);
    assert!(service.triage_attempts.is_empty());
    Ok(())
}

#[tokio::test]
async fn unsent_q3_legs_retire_on_release_change_or_first_submit_rejection() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    for rollover in [true, false] {
        let dir = tempdir()?;
        let (cfg, server) = loopback().await;
        let frame = two_q3_makers(dir.path(), at, &server)?;
        server.lock().unwrap().triage_outages = 1;
        let err = push(&cfg, dir.path(), &frame).await.unwrap_err();
        assert!(format!("{err:#}").contains("RecordOpportunityTriage"));
        let before = checkpoint(dir.path())?;
        let mut fresh = candidate_frame(at + 1000, false);
        fresh.options = DEAD_BALL_OPTIONS;
        if rollover {
            server.lock().unwrap().release = "b".repeat(64);
        } else {
            server.lock().unwrap().reject_legs = true;
            let err = push(&cfg, dir.path(), &fresh).await.unwrap_err();
            assert!(format!("{err:#}").contains("invalid input"), "{err:#}");
        }
        fresh.options = ProjectionOptions::default();
        push(&cfg, dir.path(), &fresh).await?;
        assert_eq!(before["pending"]["batches"][0]["stage"], "Confirmed");
        assert_eq!(before["pending"]["batches"][1]["stage"], "NotSubmitted");
        let after = checkpoint(dir.path())?;
        assert!(after["pending"].is_null());
        if !rollover {
            assert_eq!(after["last_rejection"]["source"], "OpportunityLegSource");
        }
        let service = server.lock().unwrap();
        assert_eq!(
            service
                .submits
                .iter()
                .filter(|b| b["source"] == "OpportunityLegSource")
                .count(),
            usize::from(!rollover)
        );
        assert_eq!(service.scans, [json!(fresh.observed_iso)]);
        assert!(service
            .records
            .iter()
            .any(|b| b["source"] == "OpportunitySource"
                && b["observedAt"] == fresh.observed_iso
                && b["deleted"].as_array().unwrap().len() == 2));
    }
    Ok(())
}

#[tokio::test]
async fn failed_q3_triage_blocks_new_legs_and_recovers_the_original_frame() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let first = two_q3_makers(dir.path(), at, &server)?;
    push(&cfg, dir.path(), &first).await?;
    let next = two_q3_makers(dir.path(), at + 1000, &server)?;
    {
        let mut service = server.lock().unwrap();
        service.maker_steps.clear();
        service.triage_attempts.clear();
        service.triage_outages = 1;
    }
    let err = push(&cfg, dir.path(), &next).await.unwrap_err();
    assert!(format!("{err:#}").contains("HTTP 503"), "{err:#}");
    {
        let mut service = server.lock().unwrap();
        assert_eq!(service.triage_attempts.len(), 2);
        assert!(
            !service
                .submits
                .iter()
                .any(|b| b["source"] == "OpportunityLegSource"
                    && b["observedAt"] == next.observed_iso)
        );
        assert_eq!(service.maker_steps, ["confirm parents", "triage"]);
        service.leg_outages = 1;
    }
    // Reopen the journal twice. The failed action must keep its request ID.
    let mut fresh = projection(at + 2000);
    let err = push(&cfg, dir.path(), &fresh).await.unwrap_err();
    assert!(err.to_string().contains("opt-ins"), "{err:#}");
    fresh.options = DEAD_BALL_OPTIONS;
    let err = push(&cfg, dir.path(), &fresh).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("OpportunityLegSource"),
        "{err:#}"
    );
    let receipt = push(&cfg, dir.path(), &fresh).await?;
    assert!(receipt.ontology_inplay_decisions.is_empty());
    let service = server.lock().unwrap();
    assert_eq!(service.triage_attempts.len(), 3);
    assert_eq!(service.triage_attempts[0], service.triage_attempts[2]);
    assert_eq!(service.triages.len(), 4);
    let legs: Vec<_> = service
        .records
        .iter()
        .filter(|b| b["source"] == "OpportunityLegSource")
        .collect();
    assert_eq!(legs.len(), 2);
    assert_eq!(legs[1]["observedAt"], next.observed_iso);
    for row in legs[1]["rows"].as_array().unwrap() {
        assert!(service.triages.iter().any(|t| t["opportunity"]["id"]
            == row["properties"]["opportunityRef"]
            && t["forecastAssessment"]["assessedAt"] == row["properties"]["entryAt"]));
    }
    assert_eq!(
        service.scans,
        [json!(first.observed_iso), json!(fresh.observed_iso)]
    );
    Ok(())
}

#[tokio::test]
async fn stalled_q3_triage_cannot_submit_legs_before_the_deadline() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let frame = two_q3_makers(dir.path(), at, &server)?;
    server.lock().unwrap().stall_triage = true;
    let writer = StateDirWriterLock::try_acquire(dir.path())?;
    // Confirm the static slate before starting the deadline for the stalled action.
    let http = Client::new();
    let proxy = Proxy::new(
        &http,
        &cfg.foundry_url,
        &cfg,
        Some(writer.state_dir()),
        tokio::time::Instant::now() + Duration::from_secs(10),
    );
    let mut cache = RelatePlanCache::default();
    project(&proxy, &frame, Some(&mut cache), at, Wave::Facts).await?;
    let err = push_projection_to_foundry_locked(
        &cfg,
        &frame,
        Some(&writer),
        Some(&mut cache),
        at,
        tokio::time::Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("deadline"), "{err:#}");
    let err = push_projection_to_foundry_locked(
        &cfg,
        &frame,
        Some(&writer),
        None,
        at,
        tokio::time::Instant::now(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("deadline"), "{err:#}");
    drop(writer);
    {
        let mut service = server.lock().unwrap();
        assert_eq!(service.triage_attempts.len(), 2);
        assert_eq!(service.maker_steps, ["confirm parents"]);
        assert!(service.scans.is_empty());
        service.stall_triage = false;
    }
    let mut fresh = projection(at + 1000);
    fresh.options = DEAD_BALL_OPTIONS;
    push(&cfg, dir.path(), &fresh).await?;
    let service = server.lock().unwrap();
    assert_eq!(
        service.maker_steps,
        [
            "confirm parents",
            "confirm parents",
            "triage",
            "triage",
            "submit legs"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn mismatched_q3_triage_receipts_do_not_unlock_legs() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let frame = two_q3_makers(dir.path(), at, &server)?;
    server.lock().unwrap().wrong_triage_id = true;
    let result = push(&cfg, dir.path(), &frame).await;
    let service = server.lock().unwrap();
    assert_eq!(service.maker_steps, ["confirm parents"]);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("RecordOpportunityTriage"));
    Ok(())
}

#[tokio::test]
async fn all_q3_makers_receive_triage_before_a_validation_error() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let frame = two_q3_makers(dir.path(), at, &server)?;
    server.lock().unwrap().fail_validation = true;
    let err = push(&cfg, dir.path(), &frame).await.unwrap_err();
    assert!(err.to_string().contains("HTTP 503"));
    let service = server.lock().unwrap();
    assert!(service.scans.is_empty());
    assert_eq!(service.triages.len(), 2);
    assert_ne!(
        service.triages[0]["opportunity"],
        service.triages[1]["opportunity"]
    );
    Ok(())
}

#[tokio::test]
async fn consecutive_q3_makers_share_one_batch_and_reuse_links() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let mut cache = RelatePlanCache::default();
    for time in [at, at + 1000] {
        let frame = two_q3_makers(dir.path(), time, &server)?;
        let receipt = push_cached(&cfg, dir.path(), &frame, Some(&mut cache)).await?;
        assert_eq!(receipt.ontology_inplay_decisions.len(), 2);
        let service = server.lock().unwrap();
        let links = service
            .links
            .iter()
            .filter(|k| k.as_str().is_some_and(|key| key.starts_with("src:opp")))
            .count();
        assert_eq!(
            links, 2,
            "one parent and one leg link request across both frames"
        );
        for source in ["OpportunitySource", "OpportunityLegSource"] {
            let batches: Vec<_> = service
                .records
                .iter()
                .filter(|b| b["source"] == source && b["observedAt"] == frame.observed_iso)
                .collect();
            assert_eq!(batches.len(), 1);
            let rows = batches[0]["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for row in rows {
                let id = if source == "OpportunitySource" {
                    &row["key"]
                } else {
                    &row["properties"]["opportunityRef"]
                };
                let triage = service
                    .triages
                    .iter()
                    .rev()
                    .find(|t| t["opportunity"]["id"] == *id)
                    .unwrap();
                assert_eq!(
                    triage["forecastAssessment"]["assessedAt"],
                    frame.observed_iso
                );
                if source == "OpportunityLegSource" {
                    assert_eq!(row["properties"]["entryAt"], frame.observed_iso);
                } else {
                    assert_eq!(
                        row["properties"]["estimatedEdgeBps"],
                        triage["estimatedEdgeBps"]
                    );
                }
            }
        }
    }
    assert_eq!(server.lock().unwrap().triages.len(), 4);
    Ok(())
}

#[tokio::test]
async fn end_q3_model_to_ontology_to_cached_dead_ball_quote() -> Result<()> {
    use crate::nba_cross_market::l2_inplay_tape::{
        arm_ontology_adjudicated_dead_ball_quotes_cached, persist_l2_tape_frame,
        VerifiedTapeWatermark,
    };
    let dir = tempdir()?;
    let tape = tempdir()?;
    let (cfg, server) = loopback().await;
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let build = |time, options| end_q3_frame(dir.path(), time, options, 2.0, false);
    let mut options = ProjectionOptions {
        event_checkpoints: true,
        ..Default::default()
    };
    let (without_quotes, _) = build(at - 1000, options)?;
    assert!(push(&cfg, dir.path(), &without_quotes)
        .await?
        .ontology_inplay_decisions
        .is_empty());
    assert!(server.lock().unwrap().evaluations.is_empty());
    options.market_quotes = true;
    let (current, tape_game) = build(at, options)?;
    assert!(candidate_ids(&current.ordered_batches).is_empty());
    server.lock().unwrap().assessments = vec![maker_assessment(&current, "BOS")];
    let receipt = push(&cfg, dir.path(), &current).await?;
    assert_eq!(receipt.ontology_inplay_decisions.len(), 1);
    assert_eq!(receipt.ontology_inplay_decisions[0].token_id, "bos");
    persist_l2_tape_frame(tape.path(), "2026-12-23", at, vec![tape_game])?;
    assert_eq!(
        arm_ontology_adjudicated_dead_ball_quotes_cached(
            tape.path(),
            &receipt.ontology_inplay_decisions,
            at + 1,
            &mut VerifiedTapeWatermark::default()
        )?,
        1
    );
    {
        let service = server.lock().unwrap();
        let leg = service
            .records
            .iter()
            .find(|b| b["source"] == "OpportunityLegSource")
            .unwrap();
        assert_eq!(leg["rows"][0]["properties"]["entryPrice"], "0.37");
        assert_eq!(leg["rows"][0]["properties"]["size"]["amount"], "86.88");
        assert_eq!(service.triages.len(), 1);
    }
    // Returning the old assessment for the next book cannot renew the quote.
    let (later, _) = build(at + 1000, options)?;
    assert!(push(&cfg, dir.path(), &later)
        .await?
        .ontology_inplay_decisions
        .is_empty());
    let service = server.lock().unwrap();
    assert_eq!(service.evaluations.len(), 2);
    assert_eq!(service.triages.len(), 1);
    assert_eq!(
        service.records.last().unwrap()["deleted"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    Ok(())
}

const DEAD_BALL_OPTIONS: ProjectionOptions = ProjectionOptions {
    event_checkpoints: true,
    market_quotes: true,
    timeseries: false,
};

#[tokio::test]
async fn missing_kalshi_quote_rejects_graph_anchor_until_it_returns() -> Result<()> {
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let build = |t, kalshi| end_q3_frame(dir.path(), t, DEAD_BALL_OPTIONS, 0.3, kalshi);
    let (old, _) = build(at - 1_800_000, true)?;
    push(&cfg, dir.path(), &old).await?;
    let (missing, _) = build(at, false)?;
    assert!(missing
        .dead_ball_candidates
        .iter()
        .all(|c| c.markets.len() == 1));
    // MondayV3 3.20.3 returns this maker for either a 30-minute-old or a current
    // Kalshi 0.39. With only the current Poly 0.37/0.38 it returns rejected.
    let assessment = json!({
        "underlyingId":"src:underlying:nba:2026-12-23:BOS-NYK","instrumentId":"src:instrument:nba:2026-12-23:BOS-NYK:BOS",
        "executionMarketId":"src:market:polymarket:nba-bos-nyk-2026-12-23:BOS",
        "outcomeCode":"BOS","polyBid":0.37,"polyAsk":0.38,"makerBidQuote":0.37,"netMakerEdgeBps":189.43,
        "recommendedUsd":37.59,"riskState":"bounded","rejectionReason":"none","executable":false,
        "forecastAssessment":{"domainArchetype":"sports_inplay","modelId":"monday.nba_q4_ontology_l2_model.v2",
            "modelArtifactDigest":"a9c50522057d1efc25ef4d3b423e8f679582767017e5e3b0e59145879a5ed4e9",
            "marketAnchorProb":0.383973,"posteriorProb":0.388943,"uncertaintyProb":0.039001,"posteriorShiftBps":49.7,
            "windowRegime":"quiescent_safe","invalidationShockVeto":false,"recommendedExecutionTier":"maker_zero_fee_bid",
            "cancelBeforeLiveResume":true,"causalSummary":"[END_Q3|BOS] q4MarginDiff=0.3 b2bDiff=0 lateQ3RestDiff=0 oppFoul4PlusDiff=0 dead_ball_zero_fee_maker_net_bps=189.43",
            "assessedAt":missing.observed_iso}
    });
    server.lock().unwrap().assessments = vec![assessment];
    let rejected = push(&cfg, dir.path(), &missing).await?;
    assert!(rejected.ontology_inplay_decisions.is_empty());
    {
        let service = server.lock().unwrap();
        assert!(service.triages.is_empty());
        assert!(!service
            .records
            .iter()
            .any(|b| b["source"] == "OpportunitySource"));
        let kalshi = service
            .records
            .iter()
            .filter(|b| b["source"] == "MarketRegimeSource")
            .flat_map(|b| b["rows"].as_array().unwrap())
            .find(|r| r["properties"]["midPrice"] == "0.39")
            .unwrap();
        assert_eq!(kalshi["properties"]["eventAt"], old.observed_iso);
    }
    let (fresh, _) = build(at + 1000, true)?;
    server.lock().unwrap().assessments[0]["forecastAssessment"]["assessedAt"] =
        json!(fresh.observed_iso);
    let approved = push(&cfg, dir.path(), &fresh).await?;
    assert_eq!(approved.ontology_inplay_decisions.len(), 1);
    assert_eq!(approved.ontology_inplay_decisions[0].recommended_usd, 37.59);
    Ok(())
}

#[tokio::test]
async fn failed_q3_evaluation_defers_only_its_own_game() -> Result<()> {
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    let (current, _) = end_q3_frame(dir.path(), at, DEAD_BALL_OPTIONS, 2.0, false)?;
    let pending = &current.dead_ball_candidates[0].opportunity;
    let mut prior = candidate_frame(at - 1000, true);
    for batch in &mut prior.ordered_batches {
        if batch.source == "OpportunitySource" {
            let mut parent = batch.rows[0].clone();
            parent["key"] = json!(pending);
            batch.rows.push(parent);
        } else if batch.source == "OpportunityLegSource" {
            let mut leg = batch.rows[0].clone();
            leg["key"] = json!(format!(
                "{}:0",
                pending.replacen("src:opp:", "src:oppleg:", 1)
            ));
            leg["properties"]["opportunityRef"] = json!(pending);
            batch.rows.push(leg);
        }
    }
    push(&cfg, dir.path(), &prior).await?;
    server.lock().unwrap().failed_game = Some(current.dead_ball_candidates[0].underlying.clone());
    let err = push(&cfg, dir.path(), &current).await.unwrap_err();
    assert!(err.to_string().contains("EvaluateSportsInPlayReversal"));
    {
        let service = server.lock().unwrap();
        assert_eq!(service.evaluations.len(), 1);
        for (source, key) in [
            ("OpportunitySource", "src:opp:nba:one"),
            ("OpportunityLegSource", "src:oppleg:nba:one:0"),
        ] {
            let batch = service
                .records
                .iter()
                .find(|b| b["source"] == source && b["observedAt"] == current.observed_iso)
                .unwrap();
            assert_eq!(batch["deleted"], json!([key]));
            assert_eq!(batch["rows"], json!([]));
        }
    }
    // The next successful evaluation rejects B while A returns. Submit A
    // once and retire B without replaying or deleting the new A rows.
    server.lock().unwrap().failed_game = None;
    let (mut mixed, _) = end_q3_frame(dir.path(), at + 1000, DEAD_BALL_OPTIONS, 2.0, false)?;
    let pregame = candidate_frame(at + 1000, true);
    for batch in &mut mixed.ordered_batches {
        if matches!(batch.source, "OpportunitySource" | "OpportunityLegSource") {
            *batch = pregame
                .ordered_batches
                .iter()
                .find(|b| b.source == batch.source)
                .unwrap()
                .clone();
        }
    }
    push(&cfg, dir.path(), &mixed).await?;
    let service = server.lock().unwrap();
    for (source, returning, retired) in [
        ("OpportunitySource", "src:opp:nba:one", pending.clone()),
        (
            "OpportunityLegSource",
            "src:oppleg:nba:one:0",
            dead_ball::maker_leg_key(pending),
        ),
    ] {
        let waves: Vec<_> = service
            .records
            .iter()
            .filter(|b| b["source"] == source && b["observedAt"] == mixed.observed_iso)
            .collect();
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0]["rows"][0]["key"], returning);
        assert_eq!(waves[0]["deleted"], json!([]));
        assert_eq!(waves[1]["rows"], json!([]));
        assert_eq!(waves[1]["deleted"], json!([retired]));
    }
    Ok(())
}

#[tokio::test]
async fn applied_parent_deletion_invalidates_links_even_if_leg_submission_fails() -> Result<()> {
    let dir = tempdir()?;
    let (cfg, server) = loopback().await;
    let mut cache = RelatePlanCache::default();
    let linked = |at| {
        let mut frame = candidate_frame(at, true);
        for (object_type, key) in [
            ("Opportunity", "src:opp:nba:one"),
            ("OpportunityLeg", "src:oppleg:nba:one:0"),
        ] {
            frame.relate_plans.push(RelateTypePlan {
                domain: "Opportunity",
                object_type,
                object_ids: vec![key.into()],
                relation_names: None,
            });
        }
        frame
    };
    push_cached(&cfg, dir.path(), &linked(START), Some(&mut cache)).await?;
    let count = server.lock().unwrap().records.len();
    server.lock().unwrap().reject_at = Some(count + 1);
    assert!(push_cached(
        &cfg,
        dir.path(),
        &candidate_frame(START + 1000, false),
        Some(&mut cache)
    )
    .await
    .is_err());
    push_cached(&cfg, dir.path(), &linked(START + 2000), Some(&mut cache)).await?;
    let service = server.lock().unwrap();
    assert_eq!(
        service.records[count]["deleted"],
        json!(["src:opp:nba:one"])
    );
    for key in ["src:opp:nba:one", "src:oppleg:nba:one:0"] {
        assert_eq!(service.links.iter().filter(|k| *k == key).count(), 2);
    }
    Ok(())
}

#[tokio::test]
async fn two_q3_games_retire_decided_keys_even_when_the_other_query_fails() -> Result<()> {
    let at = DateTime::parse_from_rfc3339("2026-12-23T23:55:00Z")?.timestamp_millis();
    for (failed_team, stall) in [("LAL", false), ("BOS", false), ("LAL", true)] {
        let dir = tempdir()?;
        let (cfg, server) = loopback().await;
        let (bos, _) = end_q3_game(at, 0.3, false, "BOS", "NYK")?;
        let (lal, _) = end_q3_game(at, 0.3, false, "LAL", "SAC")?;
        let frame = build_q3_frame(dir.path(), at, DEAD_BALL_OPTIONS, vec![bos, lal])?;
        let mut prior = candidate_frame(at - 1000, true);
        for batch in &mut prior.ordered_batches {
            if !matches!(batch.source, "OpportunitySource" | "OpportunityLegSource") {
                continue;
            }
            let template = batch.rows.remove(0);
            for candidate in &frame.dead_ball_candidates {
                let mut row = template.clone();
                if batch.source == "OpportunitySource" {
                    row["key"] = json!(candidate.opportunity);
                } else {
                    row["key"] = json!(dead_ball::maker_leg_key(&candidate.opportunity));
                    row["properties"]["opportunityRef"] = json!(candidate.opportunity);
                    row["properties"]["marketRef"] = json!(candidate.markets[0]);
                }
                batch.rows.push(row);
            }
        }
        push(&cfg, dir.path(), &prior).await?;
        let failed = &frame
            .dead_ball_candidates
            .iter()
            .find(|c| c.team == failed_team)
            .unwrap()
            .underlying;
        if stall {
            server.lock().unwrap().stalled_game = Some(failed.clone());
        } else {
            server.lock().unwrap().failed_game = Some(failed.clone());
        }
        let writer = StateDirWriterLock::try_acquire(dir.path())?;
        let err = push_projection_to_foundry_locked(
            &cfg,
            &frame,
            Some(&writer),
            None,
            at,
            tokio::time::Instant::now() + Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(failed), "{err:#}");
        assert_eq!(err.to_string().contains("deadline"), stall, "{err:#}");
        let service = server.lock().unwrap();
        assert_eq!(service.evaluations.len(), 2);
        assert_eq!(service.scans.len(), 1);
        for source in ["OpportunitySource", "OpportunityLegSource"] {
            let expected: BTreeSet<_> = frame
                .dead_ball_candidates
                .iter()
                .filter(|c| c.underlying != *failed)
                .map(|c| {
                    if source == "OpportunitySource" {
                        c.opportunity.clone()
                    } else {
                        dead_ball::maker_leg_key(&c.opportunity)
                    }
                })
                .collect();
            assert_eq!(expected.len(), 2);
            let removed: Vec<_> = service
                .records
                .iter()
                .enumerate()
                .filter(|(_, b)| b["source"] == source && b["observedAt"] == frame.observed_iso)
                .collect();
            assert_eq!(
                removed.len(),
                1,
                "{source} for {failed_team}, stall={stall}"
            );
            let (index, batch) = removed[0];
            assert!(service.reads.contains(&index));
            assert_eq!(batch["rows"], json!([]));
            assert_eq!(batch["deleted"], json!(expected));
        }
    }
    Ok(())
}
