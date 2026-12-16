use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use hft_foundry_seam::executor::{
    execute_intent, replay_receipt_file, AllocationProposalRecord, CommandAllowlist,
    CommandTemplate, DeploymentIntentBundle, DeploymentReadiness, ExecuteOptions,
    FoundryHttpClient, FoundryTargetConfig, PersistedExecutionReceipt, PortfolioSnapshotRecord,
    RiskApprovalRecord, RiskAssessmentRecord, StrategyDeploymentRecord, StrategyVersionRecord,
};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::TcpListener;

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

#[derive(Clone, Default)]
struct MockFoundryState {
    fail_actions: Arc<AtomicBool>,
    fault: Arc<Mutex<&'static str>>,
    host_marker: Option<PathBuf>,
    delay_ms: u64,
    reads: Arc<AtomicUsize>,
    snapshot_reads: Arc<Mutex<Vec<String>>>,
    actions: Arc<Mutex<Vec<Value>>>,
    deployments: Arc<Mutex<Vec<Value>>>,
    objects: Arc<Mutex<Vec<(String, String, Value)>>>,
    readiness: Arc<Mutex<Option<Value>>>,
}

async fn handle_actions(
    State(state): State<MockFoundryState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if state.delay_ms != 0 {
        tokio::time::sleep(std::time::Duration::from_millis(state.delay_ms)).await;
    }
    if state.fail_actions.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "simulated foundry outage" })),
        );
    }
    state.actions.lock().expect("lock").push(body.clone());
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let fault = *state.fault.lock().unwrap();
    let input = &body["input"];
    if action == "RecordExecutionReceipt" {
        if fault == "after_receipt" {
            state.readiness.lock().unwrap().as_mut().unwrap()["approvalValid"] = json!(false);
        }
        if fault == "unreconciled_after_receipt" {
            state.objects.lock().unwrap()[4].2["properties"]["reconciled"] = json!("no");
        }
        if fault != "missing_receipt" {
            let id = input["receiptId"].as_str().unwrap();
            let mut receipt =
                json!({"ref":{"type":"ExecutionReceipt","id":id},"revision":1,"properties":input});
            if fault == "wrong_receipt" {
                receipt["properties"]["payloadDigest"] = json!("f".repeat(64));
            }
            state.objects.lock().unwrap().push((
                "ExecutionReceipt".into(),
                id.to_string(),
                receipt,
            ));
        }
    } else if fault != "missing_confirmation" {
        let (new_state, observed) = match action {
            "RecordDeploymentActivated" => ("Active", "active"),
            "RecordDeploymentActivationFailed" => ("ActivationFailed", "unknown"),
            "RecordDeploymentSuspended" => ("Suspended", "suspended"),
            "RecordDeploymentRetired" => ("Retired", "retired"),
            _ => panic!("unexpected action"),
        };
        let id = &input["receipt"]["id"];
        let observed_at = state
            .objects
            .lock()
            .unwrap()
            .iter()
            .find(|(ty, key, _)| ty == "ExecutionReceipt" && id == key)
            .unwrap()
            .2["properties"]["observedAt"]
            .clone();
        let mut deps = state.deployments.lock().unwrap();
        let dep = &mut deps[0];
        assert_eq!(dep["properties"]["deploymentId"], input["deployment"]["id"]);
        dep["revision"] = json!(4);
        let props = &mut dep["properties"];
        props.as_object_mut().unwrap().remove("revision");
        props["state"] = json!(new_state);
        props["observedState"] = json!(observed);
        props["observedAt"] = observed_at;
        props["lastReceiptRef"] = id.clone();
        if action == "RecordDeploymentActivated" {
            props["externalDeploymentId"] = input["externalDeploymentId"].clone();
        }
        if fault == "wrong_confirmation" {
            props["lastReceiptRef"] = json!("unrelated");
        }
        if fault == "lost_reply" {
            return (StatusCode::GATEWAY_TIMEOUT, Json(json!({})));
        }
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "action": action })),
    )
}

async fn handle_query(
    State(state): State<MockFoundryState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    state.reads.fetch_add(1, Ordering::SeqCst);
    if state.delay_ms != 0 {
        tokio::time::sleep(std::time::Duration::from_millis(state.delay_ms)).await;
    }
    let query = body.get("query").cloned().unwrap_or_else(|| json!({}));
    let obj_type = query.get("type").and_then(Value::as_str).unwrap_or("");
    let where_obj = query.get("where").and_then(Value::as_object);

    let after_host = state.host_marker.as_ref().is_some_and(|path| path.exists());
    let fault = *state.fault.lock().unwrap();
    if obj_type == "StrategyDeployment" {
        if after_host && fault == "drift" {
            state.deployments.lock().unwrap()[0]["revision"] = json!(4);
        }
        let deps = state.deployments.lock().expect("lock");
        let items: Vec<Value> = deps
            .iter()
            .filter(|item| {
                let props = item.get("properties").unwrap_or(item);
                let id_ok = where_obj
                    .and_then(|w| w.get("deploymentId"))
                    .and_then(Value::as_str)
                    .is_none_or(|id| props.get("deploymentId").and_then(Value::as_str) == Some(id));
                let state_ok = where_obj
                    .and_then(|w| w.get("state"))
                    .and_then(Value::as_str)
                    .is_none_or(|st| props.get("state").and_then(Value::as_str) == Some(st));
                id_ok && state_ok
            })
            .cloned()
            .collect();
        return (StatusCode::OK, Json(json!({ "items": items })));
    }

    if obj_type == "ExecutionReceipt" && query.get("filter").is_some() {
        let filter = &query["filter"];
        assert_eq!(filter["op"], "in");
        assert_eq!(filter["property"], "receiptId");
        assert_eq!(query["limit"], 2);
        let ids = filter["values"].as_array().unwrap();
        assert_eq!(ids.len(), 2);
        let items: Vec<_> = state
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(ty, id, _)| ty == obj_type && ids.iter().any(|value| value == id))
            .map(|(_, _, item)| item.clone())
            .collect();
        let cursor = (fault == "incomplete_receipts").then_some("next");
        return (
            StatusCode::OK,
            Json(json!({"items": items, "cursor":cursor})),
        );
    }
    let key = match obj_type {
        "ExecutionReceipt" => "receiptId",
        "StrategyVersion" => "versionId",
        "AllocationProposal" => "proposalId",
        "RiskAssessment" => "assessmentId",
        "RiskApproval" => "approvalId",
        "PortfolioSnapshot" => "snapshotId",
        _ => panic!("unexpected object type"),
    };
    let wanted_id = where_obj
        .and_then(|w| w.get(key))
        .and_then(Value::as_str)
        .expect("primary key");
    let mut objs = state.objects.lock().expect("lock");
    if obj_type == "PortfolioSnapshot" {
        state.snapshot_reads.lock().unwrap().push(wanted_id.into());
    }
    if after_host && fault == "redirect_after_host" && obj_type == "RiskAssessment" {
        objs[2].2["properties"]["portfolioSnapshotRef"] = json!("src:psnap:other");
    }
    if after_host && fault == "expiry" && obj_type == "RiskApproval" {
        objs[3].2["properties"]["validUntil"] = json!("2000-01-01T00:00:00Z");
    }
    let items: Vec<Value> = objs
        .iter()
        .filter(|(t, id, _)| t == obj_type && wanted_id == id)
        .map(|(_, _, val)| val.clone())
        .collect();
    (StatusCode::OK, Json(json!({ "items": items })))
}

async fn handle_functions(
    State(state): State<MockFoundryState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(
        body.get("organization").and_then(Value::as_str),
        Some("monday"),
        "POST /ontology/functions must include organization namespace"
    );
    state.reads.fetch_add(1, Ordering::SeqCst);
    if state.delay_ms != 0 {
        tokio::time::sleep(std::time::Duration::from_millis(state.delay_ms)).await;
    }
    let val = state
        .readiness
        .lock()
        .expect("lock")
        .clone()
        .unwrap_or_else(|| json!({}));
    (StatusCode::OK, Json(json!({ "result": val })))
}

async fn start_mock_foundry(state: MockFoundryState) -> String {
    let app = Router::new()
        .route("/ontology/actions", post(handle_actions))
        .route("/ontology/query", post(handle_query))
        .route("/ontology/functions", post(handle_functions))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/usr/bin/env sh\n{body}\n")).expect("write script");
    let mut perms = fs::metadata(&path).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod");
    path
}

fn build_allowlist(scripts_dir: &Path, counter_file: &Path, state_file: &Path) -> CommandAllowlist {
    let observation = active_readback();
    let activate = write_executable_script(
        scripts_dir,
        "host-activate",
        &format!(
            "echo activate >> \"{}\"\necho '{observation}' > \"{}\"\necho 'activated ok'",
            counter_file.display(),
            state_file.display()
        ),
    );
    let suspend = write_executable_script(
        scripts_dir,
        "host-suspend",
        &format!(
            "echo suspend >> \"{}\"\necho suspended > \"{}\"\necho 'suspended ok'",
            counter_file.display(),
            state_file.display()
        ),
    );
    let retire = write_executable_script(
        scripts_dir,
        "host-retire",
        &format!(
            "echo retire >> \"{}\"\necho retired > \"{}\"\necho 'retired ok'",
            counter_file.display(),
            state_file.display()
        ),
    );
    let readback = write_executable_script(
        scripts_dir,
        "host-readback",
        &format!("cat \"{}\"", state_file.display()),
    );
    CommandAllowlist {
        activate: CommandTemplate {
            program: activate.to_string_lossy().into_owned(),
            args: vec![
                "{deployment_id}".to_string(),
                "{idempotency_key}".to_string(),
            ],
        },
        suspend: CommandTemplate {
            program: suspend.to_string_lossy().into_owned(),
            args: vec!["{deployment_id}".to_string()],
        },
        retire: CommandTemplate {
            program: retire.to_string_lossy().into_owned(),
            args: vec!["{deployment_id}".to_string()],
        },
        readback: CommandTemplate {
            program: readback.to_string_lossy().into_owned(),
            args: vec!["{deployment_id}".to_string()],
        },
    }
}

fn valid_intent(state: &str, now: DateTime<Utc>) -> DeploymentIntentBundle {
    let code_digest = "a".repeat(64);
    let config_digest = "b".repeat(64);
    DeploymentIntentBundle {
        deployment: StrategyDeploymentRecord {
            deployment_id: "gov:dep:btcusdt-paper-1".to_string(),
            title: Some("BTCUSDT Paper Deployment".to_string()),
            state: state.to_string(),
            revision: "3".to_string(),
            strategy_version_ref: "src:sv:ofi-v1".to_string(),
            target_portfolio_ref: "src:portfolio:paper-main".to_string(),
            trading_account_ref: Some("src:account:binance:paper".to_string()),
            target_runtime_deployment_ref: "svc:hft-trading-tokyo".to_string(),
            environment_ref: Some("env:paper".to_string()),
            allocation_proposal_ref: Some("gov:ap:001".to_string()),
            risk_assessment_ref: Some("gov:ra:001".to_string()),
            approval_ref: Some("gov:rap:001".to_string()),
            config_digest: config_digest.clone(),
            external_deployment_id: None,
        },
        readiness: DeploymentReadiness {
            deployment_id: "gov:dep:btcusdt-paper-1".to_string(),
            state: state.to_string(),
            desired_state: Some("active".to_string()),
            observed_state: Some("unknown".to_string()),
            allocation_approved: true,
            risk_passed: true,
            approval_valid: true,
            has_external_receipt: false,
            governance_only: true,
        },
        strategy_version: StrategyVersionRecord {
            version_id: "src:sv:ofi-v1".to_string(),
            code_digest,
            model_digest: Some("c".repeat(64)),
        },
        allocation_proposal: Some(AllocationProposalRecord {
            proposal_id: "gov:ap:001".to_string(),
            version_ref: "src:sv:ofi-v1".to_string(),
            portfolio_ref: "src:portfolio:paper-main".to_string(),
            portfolio_snapshot_ref: Some("src:psnap:001".to_string()),
            amount: 1000.0,
            state: "Approved".to_string(),
        }),
        risk_assessment: Some(RiskAssessmentRecord {
            assessment_id: "gov:ra:001".to_string(),
            portfolio_snapshot_ref: "src:psnap:001".to_string(),
            strategy_version_ref: "src:sv:ofi-v1".to_string(),
            allocation_proposal_ref: "gov:ap:001".to_string(),
            result: "pass".to_string(),
            valid_until: now + Duration::hours(2),
        }),
        risk_approval: Some(RiskApprovalRecord {
            approval_id: "gov:rap:001".to_string(),
            assessment_ref: "gov:ra:001".to_string(),
            approver: "risk-officer-2".to_string(),
            portfolio_revision: "rev-42".to_string(),
            deployment_digest: config_digest,
            amount: 1500.0,
            valid_until: now + Duration::hours(2),
        }),
        portfolio_snapshot: Some(PortfolioSnapshotRecord {
            snapshot_id: "src:psnap:001".to_string(),
            portfolio_ref: "src:portfolio:paper-main".to_string(),
            revision: "rev-42".to_string(),
            reconciled: "yes".to_string(),
        }),
    }
}

#[tokio::test]
async fn end_to_end_activate_suspend_retire_against_mock_foundry() {
    let temp = TempDir::new().expect("tempdir");
    let scripts_dir = temp.path().join("bin");
    let receipt_dir = temp.path().join("receipts");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
    let counter_file = temp.path().join("invocations.log");
    let state_file = temp.path().join("runtime.state");
    let allowlist = build_allowlist(&scripts_dir, &counter_file, &state_file);

    let mock_state = MockFoundryState::default();
    let base_url = start_mock_foundry(mock_state.clone()).await;
    let foundry = FoundryTargetConfig::new(
        &base_url,
        Some("monday".to_string()),
        Some("MondayV2".to_string()),
        "test-token-value".to_string(),
        true,
    )
    .expect("target config");

    for (intent_state, expected_status, expected_action) in [
        ("Activating", "activated", "RecordDeploymentActivated"),
        (
            "SuspensionRequested",
            "suspended",
            "RecordDeploymentSuspended",
        ),
        ("RetirementRequested", "retired", "RecordDeploymentRetired"),
    ] {
        let intent = valid_intent(intent_state, fixed_now());
        seed_intent(&mock_state, &intent);
        let opts = ExecuteOptions {
            receipt_dir: receipt_dir.clone(),
            executor_id: "tokyo-exec-1".to_string(),
            allowlist: allowlist.clone(),
            foundry: Some(foundry.clone()),
            is_fixture: true,
            dry_run: false,
            now: fixed_now(),
        };
        let report = execute_intent(&intent, &opts)
            .await
            .expect("intent execution succeeds");
        assert_eq!(report.status, expected_status);
        assert_eq!(report.confirmation_action, expected_action);
        assert!(report.submitted);
        assert!(report.receipt_path.is_file());
    }

    let posted = mock_state.actions.lock().expect("lock").clone();
    assert_eq!(posted.len(), 6);
    assert_eq!(posted[0]["action"], "RecordExecutionReceipt");
    assert_eq!(
        posted[0]["input"]["operationId"],
        "monday-executor:ActivateStrategy"
    );
    assert_eq!(posted[0]["input"]["status"], "activated");
    assert_eq!(posted[1]["action"], "RecordDeploymentActivated");
    assert_eq!(posted[2]["action"], "RecordExecutionReceipt");
    assert_eq!(
        posted[2]["input"]["operationId"],
        "monday-executor:SuspendStrategy"
    );
    assert_eq!(posted[3]["action"], "RecordDeploymentSuspended");
    assert_eq!(posted[4]["action"], "RecordExecutionReceipt");
    assert_eq!(
        posted[4]["input"]["operationId"],
        "monday-executor:RetireStrategy"
    );
    assert_eq!(posted[5]["action"], "RecordDeploymentRetired");
}

#[tokio::test]
async fn poll_hydrates_live_intent_and_executes_cleanly() {
    let temp = TempDir::new().expect("tempdir");
    let scripts_dir = temp.path().join("bin");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
    let counter_file = temp.path().join("invocations.log");
    let state_file = temp.path().join("runtime.state");
    let allowlist = build_allowlist(&scripts_dir, &counter_file, &state_file);

    let mock_state = MockFoundryState::default();
    seed_intent(&mock_state, &valid_intent("Activating", wall_time()));
    let base_url = start_mock_foundry(mock_state.clone()).await;
    let foundry = FoundryTargetConfig::new(
        &base_url,
        Some("monday".to_string()),
        Some("MondayV2".to_string()),
        "live-token".to_string(),
        false,
    )
    .expect("target config");
    let client = FoundryHttpClient::new(foundry.clone()).expect("client");
    let polled = client.poll_actionable_intents().await.expect("poll");
    assert_eq!(polled.len(), 1);

    let opts = ExecuteOptions {
        receipt_dir: temp.path().join("receipts"),
        executor_id: "tokyo-exec-1".to_string(),
        allowlist,
        foundry: Some(foundry),
        is_fixture: false,
        dry_run: false,
        now: fixed_now(),
    };
    let report = execute_intent(&polled[0], &opts).await.expect("execute");
    assert!(report.submitted);
    assert_eq!(report.confirmation_action, "RecordDeploymentActivated");
}

#[tokio::test]
async fn preserves_verified_receipt_locally_on_foundry_outage_and_replays_without_rerun() {
    let temp = TempDir::new().expect("tempdir");
    let scripts_dir = temp.path().join("bin");
    let receipt_dir = temp.path().join("receipts");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
    let counter_file = temp.path().join("invocations.log");
    let state_file = temp.path().join("runtime.state");
    let allowlist = build_allowlist(&scripts_dir, &counter_file, &state_file);

    let mock_state = MockFoundryState::default();
    mock_state.fail_actions.store(true, Ordering::SeqCst);
    let base_url = start_mock_foundry(mock_state.clone()).await;
    let foundry = FoundryTargetConfig::new(
        &base_url,
        Some("monday".to_string()),
        Some("MondayV2".to_string()),
        "test-token".to_string(),
        true,
    )
    .expect("target");

    let intent = valid_intent("SuspensionRequested", fixed_now());
    seed_intent(&mock_state, &intent);
    let opts = ExecuteOptions {
        receipt_dir: receipt_dir.clone(),
        executor_id: "tokyo-exec-1".to_string(),
        allowlist,
        foundry: Some(foundry.clone()),
        is_fixture: true,
        dry_run: false,
        now: fixed_now(),
    };

    // Foundry returns HTTP 503 -> execute_intent errors, BUT receipt MUST be persisted on disk!
    let err = execute_intent(&intent, &opts)
        .await
        .expect_err("must surface Foundry HTTP 503");
    assert!(err.to_string().contains("503"));

    let entries: Vec<PathBuf> = fs::read_dir(&receipt_dir)
        .expect("read receipt dir")
        .map(|e| e.expect("entry").path())
        .collect();
    assert_eq!(entries.len(), 1);
    let receipt_path = &entries[0];

    let persisted: PersistedExecutionReceipt =
        serde_json::from_slice(&fs::read(receipt_path).expect("read receipt")).expect("parse");
    assert!(!persisted.submitted);
    assert!(persisted.last_error.is_some());
    assert_eq!(persisted.receipt_input.status, "suspended");
    assert_eq!(
        fs::read_to_string(&counter_file)
            .expect("counter")
            .lines()
            .count(),
        1
    );

    // Foundry recovers -> replay_receipt_file submits WITHOUT re-running host command!
    mock_state.fail_actions.store(false, Ordering::SeqCst);
    let replay = replay_receipt_file(receipt_path, &foundry, fixed_now())
        .await
        .expect("replay succeeds");
    assert!(replay.submitted);
    assert_eq!(replay.confirmation_action, "RecordDeploymentSuspended");

    // Host command invocation count MUST still be 1!
    assert_eq!(
        fs::read_to_string(&counter_file)
            .expect("counter")
            .lines()
            .count(),
        1
    );
    let posted = mock_state.actions.lock().expect("lock");
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[0]["action"], "RecordExecutionReceipt");
    assert_eq!(posted[1]["action"], "RecordDeploymentSuspended");
}

#[tokio::test]
async fn fails_closed_before_running_commands_on_expired_insufficient_mismatched_or_unsafe_inputs()
{
    let temp = TempDir::new().expect("tempdir");
    let scripts_dir = temp.path().join("bin");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
    let counter_file = temp.path().join("invocations.log");
    let state_file = temp.path().join("runtime.state");
    let allowlist = build_allowlist(&scripts_dir, &counter_file, &state_file);

    // 1. Credential-bearing Foundry URL rejected
    let cred_url = ["https://", "operator:topsecret@foundry.example.com"].concat();
    let err = FoundryTargetConfig::new(&cred_url, None, None, "tok".to_string(), false)
        .expect_err("credentialed URL must fail");
    assert!(err.to_string().contains("must not embed credentials"));

    // 2. Fixture intent targeting non-test / non-loopback Foundry rejected
    let prod_target = FoundryTargetConfig::new(
        "https://foundry.example.com",
        None,
        None,
        "tok".to_string(),
        true,
    )
    .expect("valid https url");
    let opts_prod_fixture = ExecuteOptions {
        receipt_dir: temp.path().join("r0"),
        executor_id: "exec".to_string(),
        allowlist: allowlist.clone(),
        foundry: Some(prod_target),
        is_fixture: true,
        dry_run: false,
        now: fixed_now(),
    };
    assert!(
        execute_intent(&valid_intent("Activating", fixed_now()), &opts_prod_fixture)
            .await
            .is_err()
    );

    // 3. Shell interpreter forbidden in allowlist
    let mut bad_allowlist = allowlist.clone();
    bad_allowlist.activate = CommandTemplate {
        program: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), "echo pwned".to_string()],
    };
    assert!(bad_allowlist.validate().is_err());

    // 4. Expired approval
    let mut expired_approval = valid_intent("Activating", fixed_now());
    expired_approval
        .risk_approval
        .as_mut()
        .expect("approval")
        .valid_until = fixed_now() - Duration::minutes(1);

    // 5. Insufficient approved amount
    let mut low_amount = valid_intent("Activating", fixed_now());
    low_amount.risk_approval.as_mut().expect("approval").amount = 500.0;

    // 6. Digest mismatch between approval and configDigest
    let mut digest_mismatch = valid_intent("Activating", fixed_now());
    digest_mismatch
        .risk_approval
        .as_mut()
        .expect("approval")
        .deployment_digest = "c".repeat(64);

    // 7. Invalid codeDigest
    let mut bad_code_digest = valid_intent("Activating", fixed_now());
    bad_code_digest.strategy_version.code_digest = "not-a-sha256".to_string();

    for (idx, bad_intent) in [
        expired_approval,
        low_amount,
        digest_mismatch,
        bad_code_digest,
    ]
    .into_iter()
    .enumerate()
    {
        let opts = ExecuteOptions {
            receipt_dir: temp.path().join(format!("r-bad-{idx}")),
            executor_id: "exec".to_string(),
            allowlist: allowlist.clone(),
            foundry: None,
            is_fixture: true,
            dry_run: false,
            now: fixed_now(),
        };
        assert!(
            execute_intent(&bad_intent, &opts).await.is_err(),
            "case {idx} must fail closed"
        );
    }

    // Confirm ZERO host commands were ever invoked across all fail-closed rejections!
    assert!(!counter_file.exists());
}

#[tokio::test]
async fn activation_failure_records_failed_receipt_and_replay_rejects_tampered_receipt() {
    let temp = TempDir::new().expect("tempdir");
    let scripts_dir = temp.path().join("bin");
    let receipt_dir = temp.path().join("receipts");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");

    let fail_activate = write_executable_script(
        &scripts_dir,
        "host-activate-fail",
        "echo 'preflight failed' >&2\nexit 1",
    );
    let readback_unknown =
        write_executable_script(&scripts_dir, "host-readback-unknown", "echo unknown");
    let allowlist = CommandAllowlist {
        activate: CommandTemplate {
            program: fail_activate.to_string_lossy().into_owned(),
            args: vec!["{deployment_id}".to_string()],
        },
        suspend: CommandTemplate {
            program: readback_unknown.to_string_lossy().into_owned(),
            args: vec![],
        },
        retire: CommandTemplate {
            program: readback_unknown.to_string_lossy().into_owned(),
            args: vec![],
        },
        readback: CommandTemplate {
            program: readback_unknown.to_string_lossy().into_owned(),
            args: vec![],
        },
    };

    let mock_state = MockFoundryState::default();
    let base_url = start_mock_foundry(mock_state.clone()).await;
    let foundry = FoundryTargetConfig::new(
        &base_url,
        Some("monday".to_string()),
        Some("MondayV2".to_string()),
        "test-token".to_string(),
        true,
    )
    .expect("target");

    let intent = valid_intent("Activating", fixed_now());
    seed_intent(&mock_state, &intent);
    let opts = ExecuteOptions {
        receipt_dir: receipt_dir.clone(),
        executor_id: "tokyo-exec-1".to_string(),
        allowlist,
        foundry: Some(foundry.clone()),
        is_fixture: true,
        dry_run: false,
        now: fixed_now(),
    };
    let report = execute_intent(&intent, &opts)
        .await
        .expect("failed activation still records receipt");
    assert_eq!(report.status, "activation_failed");
    assert_eq!(
        report.confirmation_action,
        "RecordDeploymentActivationFailed"
    );
    assert!(report.submitted);

    let posted = mock_state.actions.lock().expect("lock").clone();
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[0]["action"], "RecordExecutionReceipt");
    assert_eq!(posted[0]["input"]["status"], "activation_failed");
    assert_eq!(posted[1]["action"], "RecordDeploymentActivationFailed");

    // Mutate persisted receipt evidence -> replay MUST fail closed on payloadDigest mismatch.
    let mut persisted: PersistedExecutionReceipt =
        serde_json::from_slice(&fs::read(&report.receipt_path).expect("read")).expect("parse");
    persisted.evidence.command_stdout = "tampered".to_string();
    let tampered_path = temp.path().join("tampered-receipt.json");
    fs::write(
        &tampered_path,
        serde_json::to_vec(&persisted).expect("json"),
    )
    .expect("write tampered");
    let err = replay_receipt_file(&tampered_path, &foundry, fixed_now())
        .await
        .expect_err("tampered receipt must fail closed");
    assert!(err.to_string().contains("payloadDigest mismatch"));
}

fn prepared_activation() -> (DeploymentIntentBundle, MockFoundryState) {
    let intent = valid_intent("Activating", fixed_now());
    let mock_state = MockFoundryState::default();
    seed_intent(&mock_state, &intent);
    (intent, mock_state)
}

#[expect(
    clippy::disallowed_methods,
    reason = "loopback integration exercises the real executor wall clock"
)]
fn wall_time() -> DateTime<Utc> {
    Utc::now()
}

fn seed_intent(mock_state: &MockFoundryState, intent: &DeploymentIntentBundle) {
    let mut properties = serde_json::to_value(&intent.deployment).unwrap();
    properties.as_object_mut().unwrap().remove("revision");
    *mock_state.deployments.lock().unwrap() = vec![json!({
        "ref": {"type":"StrategyDeployment","id":intent.deployment.deployment_id},
        "revision": 3, "properties": properties,
    })];
    *mock_state.readiness.lock().expect("lock") =
        Some(serde_json::to_value(&intent.readiness).expect("json"));
    {
        let mut objs = mock_state.objects.lock().expect("lock");
        objs.clear();
        objs.push((
            "StrategyVersion".to_string(),
            "src:sv:ofi-v1".to_string(),
            json!({ "properties": serde_json::to_value(&intent.strategy_version).expect("json") }),
        ));
        objs.push((
            "AllocationProposal".to_string(),
            "gov:ap:001".to_string(),
            json!({ "properties": serde_json::to_value(&intent.allocation_proposal).expect("json") }),
        ));
        objs.push((
            "RiskAssessment".to_string(),
            "gov:ra:001".to_string(),
            json!({ "properties": serde_json::to_value(&intent.risk_assessment).expect("json") }),
        ));
        objs.push((
            "RiskApproval".to_string(),
            "gov:rap:001".to_string(),
            json!({ "properties": serde_json::to_value(&intent.risk_approval).expect("json") }),
        ));
        objs.push((
            "PortfolioSnapshot".to_string(),
            "src:psnap:001".to_string(),
            json!({ "properties": serde_json::to_value(&intent.portfolio_snapshot).expect("json") }),
        ));
        for (ty, id, item) in objs.iter_mut() {
            item["ref"] = json!({"type":ty,"id":id});
            item["revision"] = json!(1);
        }
    }
}

#[tokio::test]
#[ignore = "loopback benchmark with a fixed 4 ms delay for each Foundry read"]
async fn measure_activation_proof_latency() {
    let (mut intent, mut state) = prepared_activation();
    // Keep this benchmark's payload identical to the pre-modelDigest executor.
    intent.strategy_version.model_digest = None;
    state.deployments.lock().unwrap()[0] = json!({"revision":"3","properties":intent.deployment});
    for (_, _, item) in state.objects.lock().unwrap().iter_mut() {
        *item = json!({"properties":item["properties"]});
    }
    state.objects.lock().unwrap()[0].2["properties"] =
        serde_json::to_value(&intent.strategy_version).unwrap();
    state.delay_ms = 4;
    let url = start_mock_foundry(state.clone()).await;
    let config = FoundryTargetConfig::new(&url, None, None, "test".into(), true).unwrap();
    let client = FoundryHttpClient::new(config).unwrap();
    let mut samples = Vec::new();
    for iteration in 0..23 {
        let start = std::time::Instant::now();
        let proof = client
            .fetch_deployment_intent(&intent.deployment.deployment_id)
            .await
            .unwrap();
        hft_foundry_seam::executor::verify_intent_before_execution(&proof, fixed_now()).unwrap();
        let elapsed = start.elapsed().as_micros();
        assert_eq!(
            serde_json::to_value(proof).unwrap(),
            serde_json::to_value(&intent).unwrap()
        );
        assert_eq!(state.reads.swap(0, Ordering::SeqCst), 7);
        if iteration >= 3 {
            samples.push(elapsed);
        }
    }
    assert!(state.actions.lock().unwrap().is_empty());
    println!("proof_us={samples:?}");
}

fn active_readback() -> Value {
    json!({
        "observedState": "active",
        "deploymentId": "gov:dep:btcusdt-paper-1",
        "revision": "3",
        "externalDeploymentId": "monday:v2:7e70d47cc3c1958c784a4d094676be5e003db6de096cda2766d7a1521ade302b",
        "targetRuntimeDeploymentRef": "svc:hft-trading-tokyo",
        "strategyVersionRef": "src:sv:ofi-v1",
        "codeDigest": "a".repeat(64),
        "configDigest": "b".repeat(64),
        "modelDigest": "c".repeat(64),
    })
}

fn offline_options(temp: &TempDir) -> ExecuteOptions {
    let dir = temp.path();
    ExecuteOptions {
        receipt_dir: dir.join("receipts"),
        executor_id: "paper-test".into(),
        allowlist: build_allowlist(dir, &dir.join("counter"), &dir.join("state")),
        foundry: None,
        is_fixture: true,
        dry_run: false,
        now: fixed_now(),
    }
}

#[tokio::test]
async fn activation_needs_matching_observation_and_dry_run_never_executes() {
    let temp = TempDir::new().unwrap();
    let mut opts = offline_options(&temp);
    let intent = valid_intent("Activating", fixed_now());
    opts.dry_run = true;
    let report = execute_intent(&intent, &opts).await.unwrap();
    assert_eq!(report.status, "dry_run_verified");
    assert!(
        !report.submitted && !report.receipt_path.exists() && !temp.path().join("counter").exists()
    );
    opts.dry_run = false;
    let mut cases = vec![
        "active".to_owned(),
        r#"{"observedState":"active"}"#.to_owned(),
    ];
    let expected = active_readback();
    for field in expected.as_object().unwrap().keys() {
        let mut changed = expected.clone();
        changed[field] = json!("other");
        cases.push(changed.to_string());
        changed.as_object_mut().unwrap().remove(field);
        cases.push(changed.to_string());
    }
    for (idx, invalid) in cases.iter().enumerate() {
        opts.receipt_dir = temp.path().join(format!("bad-{idx}"));
        opts.allowlist.readback.program =
            write_executable_script(temp.path(), "observe-bad", &format!("echo '{invalid}'"))
                .to_string_lossy()
                .into_owned();
        let result = execute_intent(&intent, &opts).await.unwrap();
        assert_eq!(result.status, "activation_failed", "case {idx}");
        assert_eq!(
            result.confirmation_action,
            "RecordDeploymentActivationFailed"
        );
    }
}

#[tokio::test]
async fn v2_cutover_rejects_original_or_relabelled_v1_before_reads_or_writes() {
    let temp = TempDir::new().unwrap();
    let (intent, state) = prepared_activation();
    let target = loopback_target(&state).await;
    let opts = offline_options(&temp);
    let path = execute_intent(&intent, &opts).await.unwrap().receipt_path;
    let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(receipt["schemaVersion"], "monday-execution-receipt/v2");
    for (version, original_shape) in [("v3", false), ("v1", false), ("v1", true)] {
        receipt["schemaVersion"] = json!(format!("monday-execution-receipt/{version}"));
        if original_shape {
            let evidence = receipt["evidence"].as_object_mut().unwrap();
            for key in [
                "requestedDeployment",
                "modelDigest",
                "isFixture",
                "verifiedSource",
            ] {
                assert!(evidence.remove(key).is_some());
            }
        }
        let bytes = serde_json::to_vec(&receipt).unwrap();
        fs::write(&path, &bytes).unwrap();
        let error = replay_receipt_file(&path, &target, fixed_now())
            .await
            .unwrap_err()
            .to_string();
        if version == "v1" {
            assert!(
                error.contains("Inventory pending v1 receipts before cutover"),
                "{error}"
            );
        } else {
            assert!(error.contains("unsupported execution receipt schema"));
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(execute_intent(&intent, &opts).await.is_err());
    }
    assert_eq!(state.reads.load(Ordering::SeqCst), 0);
    assert!(state.actions.lock().unwrap().is_empty());
    assert_ran_once(&temp);
}

#[tokio::test]
async fn activation_replay_rechecks_approval_revision_and_action_before_any_write() {
    let temp = TempDir::new().unwrap();
    let (intent, state) = prepared_activation();
    let url = start_mock_foundry(state.clone()).await;
    let target = FoundryTargetConfig::new(&url, None, None, "test".into(), true).unwrap();
    let report = execute_intent(&intent, &offline_options(&temp))
        .await
        .unwrap();
    assert_eq!(report.status, "activated");
    let original = fs::read(&report.receipt_path).unwrap();
    let mut saved: PersistedExecutionReceipt = serde_json::from_slice(&original).unwrap();
    if let hft_foundry_seam::executor::DeploymentConfirmationAction::RecordDeploymentActivated {
        deployment_id,
        ..
    } = &mut saved.confirmation_action
    {
        *deployment_id = "gov:other".into();
    }
    fs::write(&report.receipt_path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(
        replay_receipt_file(&report.receipt_path, &target, fixed_now())
            .await
            .is_err()
    );
    fs::write(&report.receipt_path, original).unwrap();

    for revision in ["4", "3"] {
        {
            let mut deps = state.deployments.lock().unwrap();
            deps[0]["revision"] = json!(revision);
            deps[0]["properties"]["revision"] = json!(revision);
        }
        let now = if revision == "4" {
            fixed_now()
        } else {
            fixed_now() + Duration::hours(3)
        };
        assert!(replay_receipt_file(&report.receipt_path, &target, now)
            .await
            .is_err());
    }
    assert!(state.actions.lock().unwrap().is_empty());
    assert!(
        replay_receipt_file(&report.receipt_path, &target, fixed_now())
            .await
            .unwrap()
            .submitted
    );
    assert_eq!(state.actions.lock().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(temp.path().join("counter"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn missing_or_conflicting_revisions_and_ambiguous_lookups_cannot_hydrate() {
    let (intent, state) = prepared_activation();
    let url = start_mock_foundry(state.clone()).await;
    let config = FoundryTargetConfig::new(&url, None, None, "test".into(), true).unwrap();
    let client = FoundryHttpClient::new(config).unwrap();
    let original = state.deployments.lock().unwrap()[0].clone();
    let id = &intent.deployment.deployment_id;
    let mut missing = original.clone();
    missing.as_object_mut().unwrap().remove("revision");
    missing["properties"]
        .as_object_mut()
        .unwrap()
        .remove("revision");
    let mut conflict = original.clone();
    conflict["properties"]["revision"] = json!("other");
    let mut wrong = original.clone();
    wrong["ref"] = json!({"type":"StrategyDeployment","id":"other"});
    for bad in [
        vec![missing],
        vec![conflict],
        vec![wrong],
        vec![original.clone(), original],
    ] {
        *state.deployments.lock().unwrap() = bad;
        assert!(client.fetch_deployment_intent(id).await.is_err());
    }
    assert!(state.actions.lock().unwrap().is_empty());
}

async fn loopback_target(state: &MockFoundryState) -> FoundryTargetConfig {
    let url = start_mock_foundry(state.clone()).await;
    FoundryTargetConfig::new(&url, None, None, "test".into(), true).unwrap()
}

fn local_receipt(opts: &ExecuteOptions) -> PathBuf {
    fs::read_dir(&opts.receipt_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

fn assert_ran_once(temp: &TempDir) {
    assert_eq!(
        fs::read_to_string(temp.path().join("counter"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn two_successful_responses_cannot_replace_readback_and_replay_recovers_partial_writes() {
    for (fault, writes) in [
        ("missing_receipt", 1),
        ("wrong_receipt", 1),
        ("missing_confirmation", 2),
        ("wrong_confirmation", 2),
        ("lost_reply", 2),
    ] {
        let temp = TempDir::new().unwrap();
        let (intent, state) = prepared_activation();
        *state.fault.lock().unwrap() = fault;
        let target = loopback_target(&state).await;
        let mut opts = offline_options(&temp);
        opts.foundry = Some(target.clone());
        assert!(execute_intent(&intent, &opts).await.is_err(), "{fault}");
        let path = local_receipt(&opts);
        let persisted: PersistedExecutionReceipt =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(!persisted.submitted && persisted.last_error.is_some());
        assert_eq!(state.actions.lock().unwrap().len(), writes);
        assert!(execute_intent(&intent, &opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("replay-receipt"));
        *state.fault.lock().unwrap() = "";
        let recovered = replay_receipt_file(&path, &target, fixed_now()).await;
        if fault.starts_with("wrong") {
            assert!(recovered.is_err());
            assert_eq!(state.actions.lock().unwrap().len(), writes);
        } else {
            assert!(recovered.unwrap().submitted);
            let total = state.actions.lock().unwrap().len();
            assert_eq!(total, if fault == "lost_reply" { 2 } else { 3 });
            assert!(
                replay_receipt_file(&path, &target, fixed_now() + Duration::days(1))
                    .await
                    .unwrap()
                    .submitted
            );
            assert_eq!(state.actions.lock().unwrap().len(), total);
        }
        assert_ran_once(&temp);
    }
}

#[tokio::test]
async fn stop_and_failed_activation_replays_check_identity_even_after_approval_expires() {
    for kind in ["Activating", "SuspensionRequested", "RetirementRequested"] {
        let temp = TempDir::new().unwrap();
        let mut opts = offline_options(&temp);
        if kind == "Activating" {
            opts.allowlist.readback.program =
                write_executable_script(temp.path(), "fail-readback", "echo unknown")
                    .to_string_lossy()
                    .into_owned();
        }
        let intent = valid_intent(kind, fixed_now());
        let report = execute_intent(&intent, &opts).await.unwrap();
        let state = MockFoundryState::default();
        let target = loopback_target(&state).await;
        let expired = fixed_now() + Duration::days(1);
        for field in [
            "revision",
            "state",
            "targetRuntimeDeploymentRef",
            "strategyVersionRef",
            "configDigest",
            "codeDigest",
            "modelDigest",
        ] {
            seed_intent(&state, &intent);
            match field {
                "revision" => state.deployments.lock().unwrap()[0]["revision"] = json!(4),
                "codeDigest" | "modelDigest" => {
                    state.objects.lock().unwrap()[0].2["properties"][field] = json!("e".repeat(64))
                }
                _ => state.deployments.lock().unwrap()[0]["properties"][field] = json!("changed"),
            }
            assert!(
                replay_receipt_file(&report.receipt_path, &target, expired)
                    .await
                    .is_err(),
                "{kind} {field}"
            );
        }
        assert!(state.actions.lock().unwrap().is_empty());
        seed_intent(&state, &intent);
        state
            .objects
            .lock()
            .unwrap()
            .retain(|(ty, _, _)| ty == "StrategyVersion");
        assert!(
            replay_receipt_file(&report.receipt_path, &target, expired)
                .await
                .unwrap()
                .submitted
        );
        assert_ran_once(&temp);
    }
}

#[tokio::test]
async fn real_input_rechecks_gates_before_host_and_before_each_write() {
    for fault in [
        "prior_drift",
        "stale_clock",
        "expiry",
        "drift",
        "after_receipt",
        "redirect_after_host",
        "unreconciled_after_receipt",
    ] {
        let temp = TempDir::new().unwrap();
        let mut opts = offline_options(&temp);
        opts.is_fixture = false;
        let now = wall_time();
        opts.now = now - Duration::days(1);
        let intent = valid_intent(
            "Activating",
            if fault == "stale_clock" {
                opts.now
            } else {
                now
            },
        );
        let state = MockFoundryState {
            host_marker: Some(temp.path().join("counter")),
            ..Default::default()
        };
        seed_intent(&state, &intent);
        *state.fault.lock().unwrap() = fault;
        if fault == "prior_drift" {
            state.deployments.lock().unwrap()[0]["revision"] = json!(4);
        }
        opts.foundry = Some(loopback_target(&state).await);
        let error = execute_intent(&intent, &opts)
            .await
            .unwrap_err()
            .to_string();
        if matches!(fault, "stale_clock" | "prior_drift") {
            assert!(!temp.path().join("counter").exists());
        } else {
            assert_ran_once(&temp);
            let saved: PersistedExecutionReceipt =
                serde_json::from_slice(&fs::read(local_receipt(&opts)).unwrap()).unwrap();
            assert!(!saved.submitted && saved.evidence.observed_at >= now);
            if fault == "expiry" {
                assert!(error.contains("expired"), "{error}");
            }
            if fault == "redirect_after_host" {
                assert!(error.contains("changed portfolioSnapshotRef"), "{error}");
                assert_eq!(*state.snapshot_reads.lock().unwrap(), ["src:psnap:001"; 2]);
            }
            if fault == "unreconciled_after_receipt" {
                assert!(error.contains("reconciled"), "{error}");
                assert_eq!(*state.snapshot_reads.lock().unwrap(), ["src:psnap:001"; 3]);
            }
        }
        assert_eq!(
            state.actions.lock().unwrap().len(),
            usize::from(fault.ends_with("after_receipt"))
        );
    }
}

#[tokio::test]
async fn duplicate_poll_or_conflicting_local_receipt_never_runs_host() {
    let temp = TempDir::new().unwrap();
    let (intent, state) = prepared_activation();
    let mut duplicate = state.deployments.lock().unwrap()[0].clone();
    duplicate["revision"] = json!(4);
    state.deployments.lock().unwrap().push(duplicate);
    let client = FoundryHttpClient::new(loopback_target(&state).await).unwrap();
    let error = client.poll_actionable_intents().await.unwrap_err();
    assert!(error.to_string().contains("duplicate deploymentId"));
    let mut opts = offline_options(&temp);
    opts.dry_run = true;
    let path = execute_intent(&intent, &opts).await.unwrap().receipt_path;
    fs::create_dir_all(&opts.receipt_dir).unwrap();
    fs::write(&path, "different identity").unwrap();
    opts.dry_run = false;
    assert!(execute_intent(&intent, &opts).await.is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "different identity");
    assert!(!temp.path().join("counter").exists());
    assert!(state.actions.lock().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "loopback full activation with 4 ms per Foundry request and a local test command"]
async fn measure_activation_cycle_latency() {
    let state = MockFoundryState {
        delay_ms: 4,
        ..Default::default()
    };
    let target = loopback_target(&state).await;
    let client = FoundryHttpClient::new(target.clone()).unwrap();
    let mut samples = Vec::new();
    for iteration in 0..11 {
        let temp = TempDir::new().unwrap();
        let mut opts = offline_options(&temp);
        opts.is_fixture = false;
        opts.foundry = Some(target.clone());
        opts.now = wall_time();
        let intent = valid_intent("Activating", opts.now);
        seed_intent(&state, &intent);
        state.actions.lock().unwrap().clear();
        let start = std::time::Instant::now();
        let bundle = client
            .fetch_deployment_intent(&intent.deployment.deployment_id)
            .await
            .unwrap();
        let report = execute_intent(&bundle, &opts).await.unwrap();
        let elapsed = start.elapsed().as_micros();
        assert_eq!(report.status, "activated");
        assert!(report.submitted);
        assert_eq!(state.reads.swap(0, Ordering::SeqCst), 34);
        assert_eq!(state.actions.lock().unwrap().len(), 2);
        assert_eq!(
            state.deployments.lock().unwrap()[0]["properties"]["lastReceiptRef"],
            report.receipt_id
        );
        assert_ran_once(&temp);
        if iteration > 0 {
            samples.push(elapsed);
        }
    }
    println!("cycle_us={samples:?}");
}

#[tokio::test]
async fn v2_receipts_keep_distinct_long_and_similarly_spelled_targets_separate() {
    use std::collections::HashSet;
    let temp = TempDir::new().unwrap();
    let mut opts = offline_options(&temp);
    let state = MockFoundryState::default();
    opts.foundry = Some(loopback_target(&state).await);
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    let mut external = HashSet::new();
    for id in [
        "a:b".into(),
        "a-b".into(),
        "x".repeat(110),
        format!("{}a", "y".repeat(120)),
        format!("{}b", "y".repeat(120)),
        "explicit".into(),
    ] {
        let mut intent = valid_intent("Activating", fixed_now());
        intent.deployment.deployment_id.clone_from(&id);
        intent.readiness.deployment_id.clone_from(&id);
        let digest =
            hft_fs_safety::sha256_bytes([id.as_str(), "3", "activate"].join("\0").as_bytes());
        let ext = if id == "explicit" {
            intent.deployment.external_deployment_id = Some("host:fixed".to_owned());
            "host:fixed".to_owned()
        } else {
            format!("monday:v2:{digest}")
        };
        assert!(external.insert(ext.clone()));
        let mut observation = active_readback();
        observation["deploymentId"] = json!(id);
        observation["externalDeploymentId"] = json!(ext);
        opts.allowlist.readback.program = write_executable_script(
            temp.path(),
            "observe-activation",
            &format!("echo '{observation}'"),
        )
        .to_string_lossy()
        .into_owned();
        seed_intent(&state, &intent);
        let report = execute_intent(&intent, &opts).await.unwrap();
        assert_eq!(report.status, "activated");
        assert_eq!(report.receipt_id, format!("rcpt:exec:v2:{digest}"));
        assert!(hft_foundry_seam::seam_schema::is_valid_ontology_key(
            &report.receipt_id
        ));
        assert!(ids.insert(report.receipt_id));
        assert!(paths.insert(report.receipt_path));
        assert!(execute_intent(&intent, &opts).await.is_err());
        if id.len() == 110 {
            intent.deployment.state = "SuspensionRequested".into();
            intent.readiness.state.clone_from(&intent.deployment.state);
            intent.deployment.external_deployment_id = Some(ext);
            seed_intent(&state, &intent);
            opts.allowlist.readback.program = temp
                .path()
                .join("host-readback")
                .to_string_lossy()
                .into_owned();
            let stop = execute_intent(&intent, &opts).await.unwrap();
            assert_eq!(stop.status, "suspended");
            assert!(ids.insert(stop.receipt_id));
            assert!(paths.insert(stop.receipt_path));
        }
    }
    assert_eq!(paths.len(), 7);
    assert_eq!(
        fs::read_to_string(temp.path().join("counter"))
            .unwrap()
            .lines()
            .count(),
        7
    );
    assert_eq!(state.actions.lock().unwrap().len(), 14);
}

#[tokio::test]
async fn writer_lock_and_legacy_path_prevent_duplicate_host_execution() {
    let temp = TempDir::new().unwrap();
    let opts = offline_options(&temp);
    let (intent, _) = prepared_activation();
    fs::create_dir_all(&opts.receipt_dir).unwrap();
    let first_writer = fs::File::open(&opts.receipt_dir).unwrap();
    first_writer.try_lock().unwrap();
    let error = execute_intent(&intent, &opts).await.unwrap_err();
    assert!(error.to_string().contains("cannot lock receipt directory"));
    drop(first_writer);
    let legacy = opts
        .receipt_dir
        .join("rcpt-exec-gov-dep-btcusdt-paper-1-3-activate.json");
    fs::write(&legacy, "pending v1").unwrap();
    assert!(execute_intent(&intent, &opts)
        .await
        .unwrap_err()
        .to_string()
        .contains("legacy receipt"));
    assert_eq!(fs::read_to_string(legacy).unwrap(), "pending v1");
    assert!(!temp.path().join("counter").exists());
}

#[tokio::test]
async fn replay_uses_the_executor_source_bound_by_the_evidence_digest() {
    let temp = TempDir::new().unwrap();
    let (intent, state) = prepared_activation();
    let target = loopback_target(&state).await;
    let path = execute_intent(&intent, &offline_options(&temp))
        .await
        .unwrap()
        .receipt_path;
    let mut saved: PersistedExecutionReceipt =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved.receipt_input.verified_source = "monday-executor:other".into();
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(replay_receipt_file(&path, &target, fixed_now())
        .await
        .is_err());
    assert!(state.actions.lock().unwrap().is_empty());
    assert_eq!(state.reads.load(Ordering::SeqCst), 0);
    assert_ran_once(&temp);
}

#[tokio::test]
async fn invalid_or_unincrementable_revisions_are_rejected_before_host_execution() {
    let temp = TempDir::new().unwrap();
    let opts = offline_options(&temp);
    let (mut intent, state) = prepared_activation();
    let client = FoundryHttpClient::new(loopback_target(&state).await).unwrap();
    for raw in [
        "",
        "01",
        "+1",
        "-1",
        " 1",
        "1.0",
        "abc",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        intent.deployment.revision = raw.into();
        state.deployments.lock().unwrap()[0]["revision"] = json!(raw);
        assert!(
            client
                .fetch_deployment_intent(&intent.deployment.deployment_id)
                .await
                .is_err(),
            "{raw}"
        );
        assert!(execute_intent(&intent, &opts).await.is_err(), "{raw}");
    }
    assert!(!temp.path().join("counter").exists());
    assert!(state.actions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replacement_host_without_files_cannot_repeat_an_unconfirmed_v1_operation() {
    let temp = TempDir::new().unwrap();
    let mut opts = offline_options(&temp);
    opts.is_fixture = false;
    let intent = valid_intent("Activating", wall_time());
    let state = MockFoundryState::default();
    seed_intent(&state, &intent);
    let legacy = "rcpt:exec:gov-dep-btcusdt-paper-1:3:activate";
    state.objects.lock().unwrap().push((
        "ExecutionReceipt".into(),
        legacy.into(),
        json!({
            "ref":{"type":"ExecutionReceipt","id":legacy},
            "revision":1,
            "properties":{"receiptId":legacy,"status":"activated","payloadDigest":"d".repeat(64)}
        }),
    ));
    opts.foundry = Some(loopback_target(&state).await);
    assert!(!opts.receipt_dir.exists());
    let error = execute_intent(&intent, &opts)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Foundry contains a v1 receipt"), "{error}");
    assert!(error.contains("Reconcile"));
    // A prior receipt blocks execution before any linked object is queried.
    assert_eq!(state.reads.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_dir(&opts.receipt_dir).unwrap().count(), 0);
    assert!(!temp.path().join("counter").exists());
    assert!(state.actions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn deployment_and_assessment_drift_must_not_redirect_queries() {
    for drift in ["deployment", "assessment"] {
        let temp = TempDir::new().unwrap();
        let mut opts = offline_options(&temp);
        opts.is_fixture = false;
        let intent = valid_intent("Activating", wall_time());
        let state = MockFoundryState::default();
        seed_intent(&state, &intent);
        opts.foundry = Some(loopback_target(&state).await);
        if drift == "deployment" {
            state.deployments.lock().unwrap()[0]["properties"]["riskAssessmentRef"] =
                json!("gov:ra:other");
        } else {
            state.objects.lock().unwrap()[2].2["properties"]["portfolioSnapshotRef"] =
                json!("src:psnap:other");
        }
        let error = execute_intent(&intent, &opts)
            .await
            .unwrap_err()
            .to_string();
        if drift == "deployment" {
            assert!(error.contains("intent changed"), "{error}");
            assert_eq!(state.reads.load(Ordering::SeqCst), 2);
        } else {
            assert!(error.contains("changed portfolioSnapshotRef"), "{error}");
            assert_eq!(*state.snapshot_reads.lock().unwrap(), ["src:psnap:001"]);
        }
        assert!(!temp.path().join("counter").exists());
        assert!(state.actions.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn incomplete_or_existing_v2_receipts_block_the_replacement_host() {
    for fault in ["incomplete_receipts", "remote_v2"] {
        let temp = TempDir::new().unwrap();
        let mut opts = offline_options(&temp);
        opts.is_fixture = false;
        let intent = valid_intent("Activating", wall_time());
        let state = MockFoundryState::default();
        seed_intent(&state, &intent);
        opts.foundry = Some(loopback_target(&state).await);
        *state.fault.lock().unwrap() = fault;
        if fault == "remote_v2" {
            opts.dry_run = true;
            let id = execute_intent(&intent, &opts).await.unwrap().receipt_id;
            opts.dry_run = false;
            state.objects.lock().unwrap().push((
                "ExecutionReceipt".into(),
                id.clone(),
                json!({"properties":{"receiptId":id}}),
            ));
        }
        let error = execute_intent(&intent, &opts)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(if fault == "remote_v2" {
                "already has"
            } else {
                "incomplete"
            }),
            "{error}"
        );
        assert!(!temp.path().join("counter").exists());
        assert!(state.actions.lock().unwrap().is_empty());
    }
}

#[test]
fn activation_requires_the_same_snapshot_as_the_allocation() {
    for snapshot in [None, Some("src:psnap:other".to_owned())] {
        let mut intent = valid_intent("Activating", fixed_now());
        intent
            .allocation_proposal
            .as_mut()
            .unwrap()
            .portfolio_snapshot_ref = snapshot;
        let error =
            hft_foundry_seam::executor::verify_intent_before_execution(&intent, fixed_now())
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("AllocationProposal portfolioSnapshotRef"),
            "{error}"
        );
    }
}
