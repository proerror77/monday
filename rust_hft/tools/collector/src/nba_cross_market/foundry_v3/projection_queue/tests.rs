use super::*;
use crate::nba_cross_market::{
    ledger::{persist_scan_frame_and_ledger, StateDirWriterLock},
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
struct Server {
    release: String,
    submits: Vec<Value>,
    records: Vec<Value>,
    releases: Vec<String>,
    switch_at: Option<usize>,
    reject_at: Option<usize>,
    wrong_ontology: bool,
    slow_scan: bool,
    switch_during_scan: bool,
    reads: Vec<usize>,
    scans: Vec<Value>,
    links: Vec<Value>,
    points: Vec<Value>,
    state: &'static str,
    lose_response: Option<usize>,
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
                Some(json!({
                    "id":if self.wrong_id {"wrong".to_owned()} else {id.to_string()},
                    "source":batch["source"],"stream":STREAM_NAME,"state":self.state,
                    "offset":(id+1).to_string(),"release":self.releases[id],"mode":"stream","digest":"d".repeat(64),
                    "applied_offset":(id+1).to_string(),
                    "streamStatus":{"projectedAtCursor":{"offset":(id+1).to_string(),
                        "observedAt": if self.wrong_proof { Value::Null } else {batch["observedAt"].clone()} }}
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
                assert_eq!(body["action"], "RelateV3DomainRecords");
                self.links.push(body["input"]["objectIds"][0].clone());
                Some(json!({"ok":true}))
            }
            "/ontology/functions" => {
                if self.switch_during_scan {
                    self.release = "b".repeat(64);
                }
                self.scans.push(body["input"]["asOf"].clone());
                Some(json!({"opportunities":[]}))
            }
            other => panic!("unexpected request {other}"),
        }
    }
}

async fn loopback() -> (FoundryTargetConfig, Arc<Mutex<Server>>) {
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
    // Reopen the state lock each time so no in-memory cache can hide a lost checkpoint.
    let writer = StateDirWriterLock::try_acquire(dir)?;
    let at = DateTime::parse_from_rfc3339(&built.observed_iso)?.timestamp_millis();
    push_projection_to_foundry_locked(
        cfg,
        built,
        Some(&writer),
        None,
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
