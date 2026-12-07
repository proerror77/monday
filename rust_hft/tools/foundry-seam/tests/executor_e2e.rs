#![forbid(unsafe_code)]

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
use std::sync::atomic::{AtomicBool, Ordering};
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
    actions: Arc<Mutex<Vec<Value>>>,
    deployments: Arc<Mutex<Vec<Value>>>,
    objects: Arc<Mutex<Vec<(String, String, Value)>>>,
    readiness: Arc<Mutex<Option<Value>>>,
}

async fn handle_actions(
    State(state): State<MockFoundryState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if state.fail_actions.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "simulated foundry outage" })),
        );
    }
    state.actions.lock().expect("lock").push(body.clone());
    let action = body.get("action").and_then(Value::as_str).unwrap_or("unknown");
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "action": action })),
    )
}

async fn handle_query(
    State(state): State<MockFoundryState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let query = body.get("query").cloned().unwrap_or_else(|| json!({}));
    let obj_type = query.get("type").and_then(Value::as_str).unwrap_or("");
    let where_obj = query.get("where").and_then(Value::as_object);

    if obj_type == "StrategyDeployment" {
        let deps = state.deployments.lock().expect("lock");
        let items: Vec<Value> = deps
            .iter()
            .filter(|item| {
                let props = item.get("properties").unwrap_or(item);
                let id_ok = where_obj
                    .and_then(|w| w.get("id"))
                    .and_then(Value::as_str)
                    .is_none_or(|id| {
                        props.get("deploymentId").and_then(Value::as_str) == Some(id)
                    });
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

    let wanted_id = where_obj.and_then(|w| w.get("id")).and_then(Value::as_str);
    let objs = state.objects.lock().expect("lock");
    let items: Vec<Value> = objs
        .iter()
        .filter(|(t, id, _)| t == obj_type && wanted_id.is_none_or(|w| w == id))
        .map(|(_, _, val)| val.clone())
        .collect();
    (StatusCode::OK, Json(json!({ "items": items })))
}

async fn handle_functions(
    State(state): State<MockFoundryState>,
    Json(_body): Json<Value>,
) -> (StatusCode, Json<Value>) {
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
    let activate = write_executable_script(
        scripts_dir,
        "host-activate",
        &format!(
            "echo activate >> \"{}\"\necho active > \"{}\"\necho 'activated ok'",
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
            args: vec!["{deployment_id}".to_string(), "{idempotency_key}".to_string()],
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
        ("SuspensionRequested", "suspended", "RecordDeploymentSuspended"),
        ("RetirementRequested", "retired", "RecordDeploymentRetired"),
    ] {
        let intent = valid_intent(intent_state, fixed_now());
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
    assert_eq!(posted[0]["input"]["operationId"], "monday-executor:ActivateStrategy");
    assert_eq!(posted[0]["input"]["status"], "activated");
    assert_eq!(posted[1]["action"], "RecordDeploymentActivated");
    assert_eq!(posted[2]["action"], "RecordExecutionReceipt");
    assert_eq!(posted[2]["input"]["operationId"], "monday-executor:SuspendStrategy");
    assert_eq!(posted[3]["action"], "RecordDeploymentSuspended");
    assert_eq!(posted[4]["action"], "RecordExecutionReceipt");
    assert_eq!(posted[4]["input"]["operationId"], "monday-executor:RetireStrategy");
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

    let intent = valid_intent("Activating", fixed_now());
    let mock_state = MockFoundryState::default();
    mock_state.deployments.lock().expect("lock").push(json!({
        "revision": "3",
        "properties": serde_json::to_value(&intent.deployment).expect("json"),
    }));
    *mock_state.readiness.lock().expect("lock") =
        Some(serde_json::to_value(&intent.readiness).expect("json"));
    {
        let mut objs = mock_state.objects.lock().expect("lock");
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
    }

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
        fs::read_to_string(&counter_file).expect("counter").lines().count(),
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
        fs::read_to_string(&counter_file).expect("counter").lines().count(),
        1
    );
    let posted = mock_state.actions.lock().expect("lock");
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[0]["action"], "RecordExecutionReceipt");
    assert_eq!(posted[1]["action"], "RecordDeploymentSuspended");
}

#[tokio::test]
async fn fails_closed_before_running_commands_on_expired_insufficient_mismatched_or_unsafe_inputs() {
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
    assert!(execute_intent(&valid_intent("Activating", fixed_now()), &opts_prod_fixture)
        .await
        .is_err());

    // 3. Shell interpreter forbidden in allowlist
    let mut bad_allowlist = allowlist.clone();
    bad_allowlist.activate = CommandTemplate {
        program: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), "echo pwned".to_string()],
    };
    assert!(bad_allowlist.validate().is_err());

    // 4. Expired approval
    let mut expired_approval = valid_intent("Activating", fixed_now());
    expired_approval.risk_approval.as_mut().expect("approval").valid_until =
        fixed_now() - Duration::minutes(1);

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
    assert_eq!(report.confirmation_action, "RecordDeploymentActivationFailed");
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
