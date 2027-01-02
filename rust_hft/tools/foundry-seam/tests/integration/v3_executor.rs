//! Loopback Foundry and an instrumented host executable. No external credentials or host actions.
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use hft_foundry_seam::executor::{CommandAllowlist, CommandTemplate, FoundryTargetConfig};
use hft_fs_safety::sha256_bytes;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::TcpListener;

const MANDATE: &str = "gov:mandate:test";

#[derive(Default)]
struct Remote {
    receipt: Option<Value>,
    confirmed: bool,
    fail: &'static str,
    locked: bool,
    state: &'static str,
    config_digest: String,
    poll_tokens: Vec<String>,
    actions: Vec<Value>,
    receipts_dir: PathBuf,
    reads: usize,
}

type Shared = Arc<Mutex<Remote>>;

async fn query(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(body["ontology"], "MondayV3");
    assert_eq!(body["organization"], "monday");
    let mut remote = state.lock().unwrap();
    remote.reads += 1;
    let query = &body["query"];
    if query["type"] == "ExecutionReceipt" {
        // The lock must already be held during the remote absence check.
        let dir = fs::File::open(&remote.receipts_dir).unwrap();
        assert!(dir.try_lock().is_err());
        assert!(query["where"]["receiptId"]
            .as_str()
            .unwrap()
            .starts_with("rcpt:v3:"));
        if remote.fail == "cursor" {
            return Json(json!({"items":[],"cursor":"more"}));
        }
        return Json(json!({"items":remote.receipt.iter().collect::<Vec<_>>() }));
    }
    assert_eq!(query["type"], "TradingMandate");
    if remote.fail == "rotate" {
        if query["where"]["state"] == "Activating" {
            remote
                .poll_tokens
                .push(headers["authorization"].to_str().unwrap().to_owned());
            fs::write(
                remote.receipts_dir.parent().unwrap().join("token"),
                "rotated-test",
            )
            .unwrap();
        }
        return Json(json!({"items":[]}));
    }
    if query["where"]
        .get("state")
        .is_some_and(|s| s != remote.state)
    {
        return Json(json!({"items":[]}));
    }
    let mut mandate = json!({
        "mandateId":MANDATE,"state":remote.state,"revision":"7","environment":"shadow",
        "configDigest":remote.config_digest,"programRef":"src:program:1",
        "portfolioRef":"src:portfolio:1","riskPolicyRef":"gov:risk:1"
    });
    if remote.state == "ShadowProbing" {
        mandate["desiredState"] = json!("active");
    }
    if remote.confirmed {
        let (state, observed) = match remote.state {
            "Activating" | "ShadowProbing" => ("ShadowProbing", "active"),
            "SuspensionRequested" => ("Suspended", "suspended"),
            "RetirementRequested" => ("Retired", "retired"),
            _ => unreachable!(),
        };
        mandate["state"] = json!(state);
        mandate["revision"] = json!("8");
        let receipt = remote.receipt.as_ref().unwrap();
        mandate["lastReceiptRef"] = receipt["receiptId"].clone();
        mandate["observedState"] = json!(observed);
        mandate["observedDigest"] = receipt["payloadDigest"].clone();
        mandate["syncDriftStatus"] = json!("in_sync");
        if remote.fail == "digest_mismatch" {
            mandate["observedDigest"] = json!("b".repeat(64));
            mandate["syncDriftStatus"] = json!("digest_mismatch");
        }
    } else if remote.fail == "drift" {
        mandate["revision"] = json!("9");
    }
    Json(json!({"items":[mandate]}))
}

async fn function(State(state): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let remote = state.lock().unwrap();
    let mut result = match body["function"].as_str().unwrap() {
        "InspectMandateReadiness" => json!({
            "mandateId":MANDATE,"state":remote.state,"upstreamHealthy":true,
            "riskPolicyValid":true,"ledgerReconciled":true,"blockingReviewCount":0,
            "driftFree":true,"heartbeatStale":false,"governanceOnly":true,
            "promotionVelocityLocked":remote.locked,"hasSealedEvaluation":false
        }),
        "CompileMandateToRustBundle" => json!({
            "schemaVersion":"monday.ontology_compiled_bundle.v3_1","mandateId":MANDATE,
            "programId":"src:program:1","environment":"shadow","rustExecutionArchetype":"TargetExposure",
            "compatible":true,"configDigest":remote.config_digest,"hardRiskEnvelope":{"allowLiveExecution":false}
        }),
        other => panic!("unexpected function {other}"),
    };
    if remote.fail == "missing_lock" {
        result
            .as_object_mut()
            .unwrap()
            .remove("promotionVelocityLocked");
    }
    Json(json!({"result":result}))
}

async fn action(State(state): State<Shared>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let mut remote = state.lock().unwrap();
    let id = body["action"].as_str().unwrap();
    remote.actions.push(body.clone());
    if id == remote.fail {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    match id {
        "RecordExecutionReceipt" => {
            assert!(remote.receipt.is_none());
            let input = &body["input"];
            let file = remote.receipts_dir.join(format!(
                "{}.json",
                input["receiptId"].as_str().unwrap().replace(':', "-")
            ));
            let persisted: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
            assert_eq!(persisted["receiptInput"], *input);
            remote.receipt = Some(input.clone());
        }
        "RecordMandateActivated" | "RecordMandateSuspended" | "RecordMandateRetired" => {
            let digest = &remote.receipt.as_ref().unwrap()["payloadDigest"];
            if id == "RecordMandateActivated" && *digest != remote.config_digest {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error":"configuration digest mismatch"})),
                );
            }
            assert_eq!(
                body["input"]["receipt"]["id"],
                remote.receipt.as_ref().unwrap()["receiptId"]
            );
            assert_eq!(body["input"]["mandate"]["id"], MANDATE);
            remote.confirmed = remote.fail != "missing_confirmation";
        }
        "RecordMandateHeartbeat" => assert_eq!(body["input"]["mandate"]["id"], MANDATE),
        _ => panic!("unexpected action {id}"),
    }
    (StatusCode::OK, Json(json!({"ok":true})))
}

struct Fixture {
    tmp: TempDir,
    remote: Shared,
    url: String,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_digest(&"a".repeat(64)).await
    }

    async fn with_digest(digest: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let receipts_dir = tmp.path().join("receipts");
        fs::create_dir(&receipts_dir).unwrap();
        let remote = Arc::new(Mutex::new(Remote {
            receipts_dir,
            state: "Activating",
            config_digest: digest.to_owned(),
            ..Remote::default()
        }));
        let app = Router::new()
            .route("/ontology/query", post(query))
            .route("/ontology/functions", post(function))
            .route("/ontology/actions", post(action))
            .with_state(remote.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let script = tmp.path().join("hostctl");
        fs::write(
            &script,
            "#!/bin/sh\necho \"$1\" >> \"$2\"\ncat host-output\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let command = |name: &str| CommandTemplate {
            program: script.display().to_string(),
            args: vec![name.into(), tmp.path().join("calls").display().to_string()],
        };
        let allowlist = CommandAllowlist {
            activate: command("activate"),
            readback: command("readback"),
            suspend: command("suspend"),
            retire: command("retire"),
        };
        fs::write(
            tmp.path().join("allowlist"),
            serde_json::to_vec(&allowlist).unwrap(),
        )
        .unwrap();
        fs::write(tmp.path().join("token"), "test-only").unwrap();
        let f = Self { tmp, remote, url };
        f.host_observation("active", digest);
        f
    }

    fn host_observation(&self, state: &str, digest: &str) {
        let value = json!({"mandateId": MANDATE, "observedState": state, "configDigest": digest,
                           "token": "sensitive-test-value"});
        self.host_payload(&value);
    }

    fn host_payload(&self, value: &Value) {
        fs::write(
            self.tmp.path().join("host-output"),
            serde_json::to_vec_pretty(value).unwrap(),
        )
        .unwrap();
    }

    fn command(&self, sub: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_monday-executor"));
        cmd.current_dir(self.tmp.path()).args([
            sub,
            "--foundry-url",
            &self.url,
            "--token-file",
            "token",
        ]);
        for var in ["FOUNDRY_TOKEN", "FOUNDRY_ONTOLOGY", "FOUNDRY_ORG"] {
            cmd.env_remove(var);
        }
        cmd
    }

    fn poll_command(&self) -> Command {
        let mut command = self.command("poll-v3");
        command.args([
            "--org",
            "monday",
            "--ontology",
            "MondayV3",
            "--receipt-dir",
            "receipts",
            "--bundle-dir",
            "bundles",
            "--allowlist",
            "allowlist",
            "--executor-id",
            "test",
            "--provider-ref",
            "test-provider",
        ]);
        command
    }

    fn poll(&self) -> Output {
        self.poll_command()
            .args(["--interval-secs", "10", "--once"])
            .output()
            .unwrap()
    }

    fn heartbeat(&self) -> Value {
        self.remote.lock().unwrap().state = "ShadowProbing";
        success(self.poll());
        let remote = self.remote.lock().unwrap();
        let action = remote.actions.last().unwrap();
        assert_eq!(action["action"], "RecordMandateHeartbeat");
        let input = &action["input"];
        let digest = input["evidenceDigest"].as_str().unwrap();
        let path = remote
            .receipts_dir
            .join(format!("heartbeats/{digest}.json"));
        let bytes = fs::read(path).unwrap();
        assert_eq!(sha256_bytes(&bytes), digest);
        let evidence: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(evidence["observedState"], input["observedState"]);
        assert_eq!(evidence["observedDigest"], input["observedDigest"]);
        input.clone()
    }

    fn file(&self) -> PathBuf {
        let operation = match self.remote.lock().unwrap().state {
            "Activating" => "activate",
            "SuspensionRequested" => "suspend",
            "RetirementRequested" => "retire",
            _ => unreachable!(),
        };
        let digest = sha256_bytes(format!("{MANDATE}\0{}\0{operation}", 7).as_bytes());
        self.tmp
            .path()
            .join(format!("receipts/rcpt-v3-{}.json", &digest[..32]))
    }

    fn replay(&self) -> Output {
        self.command("replay-v3-receipt")
            .arg("--receipt-file")
            .arg(self.file())
            .output()
            .unwrap()
    }

    fn reject_replay_with(&self, payload: &Value) {
        let path = self.file();
        let original = fs::read(&path).unwrap();
        let mut receipt: Value = serde_json::from_slice(&original).unwrap();
        // Recompute the evidence hash so replay must validate the observation itself.
        let evidence = &mut receipt["evidence"];
        evidence["readbackStdout"] = json!(payload.to_string());
        evidence.sort_all_objects();
        receipt["evidenceDigest"] = json!(sha256_bytes(&serde_json::to_vec(evidence).unwrap()));
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let reads = self.remote.lock().unwrap().reads;
        rejected(self.replay(), "missing matching V3 host observation");
        let remote = self.remote.lock().unwrap();
        assert_eq!(remote.reads, reads);
        assert_eq!(remote.actions.len(), 2);
        fs::write(path, original).unwrap();
    }

    fn fail_activation_with(&self, output: &str) {
        fs::write(self.tmp.path().join("details"), output).unwrap();
        fs::write(
            self.tmp.path().join("hostctl"),
            r#"#!/bin/sh
echo "$1" >> "$2"
if [ "$1" = activate ]; then
  cat details
  echo 'host refused' >&2
  exit 19
fi
cat host-output
"#,
        )
        .unwrap();
    }

    fn disable_readback(&self) {
        let path = self.tmp.path().join("allowlist");
        let mut allowlist: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        allowlist["readback"]["program"] = json!(self.tmp.path().join("missing-readback"));
        fs::write(path, serde_json::to_vec(&allowlist).unwrap()).unwrap();
    }

    fn assert_diagnostic(&self) -> Value {
        let pending = self.file().with_extension("pending");
        assert!(!self.file().exists());
        let bytes = fs::read(&pending).unwrap();
        assert!(bytes.len() < 4 * 1024 * 1024);
        assert_eq!(
            fs::metadata(&pending).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let contents = std::str::from_utf8(&bytes).unwrap();
        assert!(!contents.contains("sensitive-test-value") && !contents.contains("10.0.0.1"));
        hft_foundry_seam::redact::assert_no_secrets_str(contents, "diagnostic").unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["schemaVersion"], "monday-v3-mandate-evidence/v1");
        assert_eq!(doc["replayable"], false);
        assert!(doc.get("receiptInput").is_none());
        assert!(doc.get("payloadDigest").is_none());
        let mut evidence = doc["evidence"].clone();
        evidence.sort_all_objects();
        assert_eq!(
            doc["evidenceDigest"],
            sha256_bytes(&serde_json::to_vec(&evidence).unwrap())
        );
        assert_eq!(evidence["mandateId"], MANDATE);
        assert_eq!(evidence["commandExitCode"], 19);
        let reads = self.remote.lock().unwrap().reads;
        assert!(!self
            .command("replay-v3-receipt")
            .arg("--receipt-file")
            .arg(&pending)
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(self.remote.lock().unwrap().reads, reads);
        rejected(self.poll(), "unresolved V3 host execution");
        assert_eq!(fs::read(pending).unwrap(), bytes);
        assert!(self.remote.lock().unwrap().actions.is_empty());
        evidence
    }

    fn assert_once(&self) {
        assert_eq!(
            fs::read_to_string(self.tmp.path().join("calls")).unwrap(),
            "activate\nreadback\n"
        );
    }
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn rejected(output: Output, reason: &str) {
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && err.contains(reason),
        "expected {reason}, got {}: {err}",
        output.status
    );
}

fn report(output: Output) -> Value {
    let json = serde_json::from_slice(&output.stdout);
    success(output);
    json.unwrap()
}

fn signed_ecs_readback() -> (String, Value) {
    let signer = tempfile::tempdir().unwrap();
    let (digest, bytes) =
        super::bundle_sign_roundtrip::compile_signed_xs_bundle(signer.path(), MANDATE);
    let signed: Value = serde_json::from_slice(&bytes).unwrap();
    let env = &signed["envelope"];
    assert_eq!(env["bundle_hash"], digest);
    assert_ne!(env["runtime_config_hash"], env["bundle_hash"]);
    // Mirror readback_cutover in trading-ecs-hostctl.sh. Only the host metadata is synthetic.
    let payload = json!({
        "schema":"monday.hft_trading_ecs_readback.v1", "result":"active_governed",
        "cutover_sha256":sha256_bytes(b"cutover"),
        "image_reference":format!("example.invalid/hft-trading@sha256:{}", sha256_bytes(b"image")),
        "source_revision":"c".repeat(40), "release_manifest_sha256":sha256_bytes(b"release"),
        "activation_manifest_sha256":sha256_bytes(b"activation"), "envelope_sha256":sha256_bytes(&bytes),
        "policy_sha256":sha256_bytes(b"policy"), "deployment_id":env["deployment_id"],
        "asset_revision_id":env["asset_revision_id"], "promotion_id":env["promotion_id"],
        "bundle_id":env["bundle_id"], "bundle_hash":env["bundle_hash"],
        "risk_policy_hash":env["risk_policy_hash"],
        "nonce_sha256":sha256_bytes(env["nonce"].as_str().unwrap().as_bytes()),
        "activation_feedback_content_hash":sha256_bytes(b"feedback"), "mode":"Shadow",
        "nonce_consumed":true, "audit_activated":true, "activation_feedback_signature_present":true,
        "service_enabled":false, "automatic_restart_enabled":false, "live_small_enabled":false,
        "readback_at":"2026-12-23T06:01:00Z"
    });
    (digest, payload)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_ecs_bundle_roundtrips_through_activation_replay_and_heartbeat() {
    let (digest, payload) = signed_ecs_readback();
    let f = Fixture::with_digest(&digest).await;
    f.host_payload(&payload);
    success(f.poll());
    let receipt: Value = serde_json::from_slice(&fs::read(f.file()).unwrap()).unwrap();
    assert_eq!(receipt["confirmationAction"], "RecordMandateActivated");
    assert_eq!(receipt["evidence"]["configDigest"], digest);
    assert_eq!(receipt["receiptInput"]["payloadDigest"], digest);
    assert_eq!(receipt["receiptInput"]["status"], "activated");
    success(f.replay());
    f.assert_once();
    let heartbeat = f.heartbeat();
    assert_eq!(heartbeat["observedState"], "active");
    assert_eq!(heartbeat["observedDigest"], digest);
    assert_eq!(f.remote.lock().unwrap().actions.len(), 3);
    assert_eq!(
        fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
        "activate\nreadback\nreadback\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_ecs_readbacks_fail_execution_replay_and_heartbeat() {
    let (digest, payload) = signed_ecs_readback();
    let replay = Fixture::with_digest(&digest).await;
    replay.host_payload(&payload);
    success(replay.poll());
    let flags = [
        "nonce_consumed",
        "audit_activated",
        "activation_feedback_signature_present",
        "service_enabled",
        "automatic_restart_enabled",
        "live_small_enabled",
    ];
    let mut cases = vec![
        ("mode", Value::Null),
        ("mode", json!("Paper")),
        ("mode", json!("shadow")),
        ("service_enabled", json!("false")),
        ("bundle_hash", json!(sha256_bytes(b"other bundle"))),
        ("bundle_hash", json!(digest.to_ascii_uppercase())),
        ("result", json!("unexpected")),
        ("bundle_hash", Value::Null),
        ("observedState", json!("stopped")),
        ("observedState", json!("")),
        ("configDigest", json!(sha256_bytes(b"other config"))),
        ("mandateId", json!("gov:mandate:other")),
        ("schema", json!("monday.hft_trading_ecs_rollback.v1")),
    ];
    for flag in flags {
        cases.push((flag, Value::Null));
        cases.push((flag, json!(!payload[flag].as_bool().unwrap())));
    }
    for (field, value) in cases {
        let mut bad = payload.clone();
        // A plausible V3 overlay must never rescue a malformed ECS document.
        if matches!(field, "result" | "schema") || value.is_null() {
            bad["observedState"] = json!("active");
            bad["configDigest"] = json!(digest);
            bad["mandateId"] = json!(MANDATE);
        }
        if value.is_null() {
            bad.as_object_mut().unwrap().remove(field);
        } else {
            bad[field] = value;
        }
        replay.reject_replay_with(&bad);
        let f = Fixture::with_digest(&digest).await;
        f.host_payload(&bad);
        rejected(f.poll(), "missing matching V3 host observation");
        assert!(!f.file().exists() && f.file().with_extension("pending").is_file());
        assert!(f.remote.lock().unwrap().actions.is_empty());
        let heartbeat = f.heartbeat();
        assert_eq!(heartbeat["observedState"], "unknown", "{field}");
        assert!(heartbeat.get("observedDigest").is_none(), "{field}");
        assert_eq!(f.remote.lock().unwrap().actions.len(), 1);
    }
    replay.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ecs_cannot_attest_to_a_suspension_or_retirement() {
    let (digest, mut payload) = signed_ecs_readback();
    for (intent, result, observed) in [
        ("SuspensionRequested", "stopped", "suspended"),
        ("RetirementRequested", "inactive", "retired"),
    ] {
        payload["result"] = json!(result);
        let replay = Fixture::with_digest(&digest).await;
        replay.remote.lock().unwrap().state = intent;
        replay.host_observation(observed, &digest);
        success(replay.poll());
        replay.reject_replay_with(&payload);
        success(replay.replay());

        let f = Fixture::with_digest(&digest).await;
        f.remote.lock().unwrap().state = intent;
        f.host_payload(&payload);
        rejected(f.poll(), "missing matching V3 host observation");
        assert!(f.remote.lock().unwrap().actions.is_empty());
        let heartbeat = f.heartbeat();
        assert_eq!(heartbeat["observedState"], "unknown");
        assert!(heartbeat.get("observedDigest").is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_checks_lock_local_remote_and_promotion_before_host() {
    let f = Fixture::new().await;
    let target = FoundryTargetConfig::new(&f.url, None, None, "test".into(), true).unwrap();
    assert_eq!(target.ontology, "MondayV3");
    let file = f.file();
    let lock = fs::File::open(file.parent().unwrap()).unwrap();
    lock.try_lock().unwrap();
    rejected(f.poll(), "cannot lock receipt directory");
    lock.unlock().unwrap();
    fs::write(&file, "occupied").unwrap();
    rejected(f.poll(), "receipt path occupied");
    assert_eq!(fs::read_to_string(&file).unwrap(), "occupied");
    fs::remove_file(&file).unwrap();
    fs::write(file.with_extension("pending"), "unresolved").unwrap();
    rejected(f.poll(), "unresolved V3 host execution");
    fs::remove_file(file.with_extension("pending")).unwrap();
    let id = file
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .replace('-', ":");
    f.remote.lock().unwrap().receipt = Some(json!({"receiptId": id}));
    rejected(f.poll(), "already has this V3 execution receipt");
    f.remote.lock().unwrap().fail = "cursor";
    rejected(f.poll(), "incomplete governance query");
    f.remote.lock().unwrap().locked = true;
    rejected(f.poll(), "promotionVelocityLocked");
    assert!(!f.tmp.path().join("calls").exists());
    assert!(!f.tmp.path().join("bundles").exists());
    assert!(f.remote.lock().unwrap().actions.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_verifies_evidence_and_recovers_each_write_without_host_rerun() {
    let f = Fixture::new().await;
    f.remote.lock().unwrap().fail = "RecordExecutionReceipt";
    rejected(f.poll(), "503");
    let original = fs::read(f.file()).unwrap();
    assert!(!f.file().with_extension("pending").exists());
    assert!(!String::from_utf8_lossy(&original).contains("sensitive-test-value"));
    let doc: Value = serde_json::from_slice(&original).unwrap();
    let mut evidence = doc["evidence"].clone();
    evidence.sort_all_objects();
    assert_eq!(doc["schemaVersion"], "monday-v3-mandate-receipt/v1");
    assert_eq!(
        doc["evidenceDigest"],
        sha256_bytes(&serde_json::to_vec(&evidence).unwrap())
    );
    assert_eq!(
        doc["receiptInput"]["payloadDigest"],
        evidence["configDigest"]
    );
    assert_ne!(doc["evidenceDigest"], doc["receiptInput"]["payloadDigest"]);
    assert!(doc["receiptInput"].get("evidenceDigest").is_none());
    rejected(f.poll(), "receipt path occupied");
    let before = f.remote.lock().unwrap().reads;
    for pointer in [
        "/schemaVersion",
        "/evidenceDigest",
        "/evidence/commandStdout",
        "/evidence/readbackStderr",
        "/receiptInput/payloadDigest",
        "/confirmationAction",
    ] {
        let mut tampered = doc.clone();
        *tampered.pointer_mut(pointer).unwrap() = json!("tampered");
        fs::write(f.file(), serde_json::to_vec(&tampered).unwrap()).unwrap();
        rejected(f.replay(), "mismatch");
    }
    let outside = f.tmp.path().join("outside");
    fs::write(&outside, &original).unwrap();
    fs::remove_file(f.file()).unwrap();
    symlink(&outside, f.file()).unwrap();
    assert!(!f.replay().status.success());
    fs::remove_file(f.file()).unwrap();
    fs::write(f.file(), &original).unwrap();
    let alias = f.tmp.path().join("alias");
    symlink(f.file().parent().unwrap(), &alias).unwrap();
    assert!(!f
        .command("replay-v3-receipt")
        .arg("--receipt-file")
        .arg(alias.join(f.file().file_name().unwrap()))
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(before, f.remote.lock().unwrap().reads);
    f.remote.lock().unwrap().fail = "drift";
    rejected(f.replay(), "revision or state changed");
    f.remote.lock().unwrap().fail = "RecordMandateActivated";
    f.remote.lock().unwrap().locked = true;
    rejected(f.replay(), "promotionVelocityLocked");
    assert!(f.remote.lock().unwrap().receipt.is_none());
    f.remote.lock().unwrap().locked = false;
    rejected(f.replay(), "503");
    f.remote.lock().unwrap().receipt.as_mut().unwrap()["payloadDigest"] = json!("b".repeat(64));
    rejected(f.replay(), "conflicting V3 Foundry receipt");
    f.remote.lock().unwrap().receipt = Some(doc["receiptInput"].clone());
    f.remote.lock().unwrap().fail = "missing_confirmation";
    rejected(f.replay(), "confirmation missing");
    f.remote.lock().unwrap().fail = "";
    success(f.replay());
    let calls = f.remote.lock().unwrap().actions.clone();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[0]["requestId"], calls[1]["requestId"]);
    assert_eq!(calls[2]["requestId"], calls[4]["requestId"]);
    success(f.replay());
    assert_eq!(f.remote.lock().unwrap().actions, calls);
    assert_eq!(fs::read(f.file()).unwrap(), original);
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v3_active_aliases_agree_on_execution_replay_and_heartbeat() {
    let digest = "a".repeat(64);
    for alias in ["active", "running", "ok"] {
        let f = Fixture::with_digest(&digest).await;
        f.host_payload(&json!({"observedState": alias, "configDigest": digest}));
        let file = f.file();
        let poll = f.poll();
        let receipt: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(receipt["receiptInput"]["status"], "activated", "{alias}");
        let reports = report(poll);
        assert_eq!(reports[0]["observedState"], "active", "{alias}");
        let replay = report(f.replay());
        assert_eq!(replay["receiptId"], reports[0]["receiptId"]);
        assert_eq!(replay["observedState"], "active");
        assert_eq!(replay["status"], "activated");
        f.assert_once();
        let heartbeat = f.heartbeat();
        assert_eq!(heartbeat["observedState"], "active");
        assert_eq!(heartbeat["observedDigest"], digest);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v3_readback_without_mandate_id_binds_the_expected_digest() {
    let f = Fixture::new().await;
    f.host_payload(&json!({"observedState": "active", "configDigest": "b".repeat(64)}));
    rejected(f.poll(), "missing matching V3 host observation");
    assert_eq!(f.heartbeat()["observedState"], "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_poll_posts_and_reads_back_once() {
    let f = Fixture::new().await;
    success(f.poll());
    f.remote.lock().unwrap().fail = "digest_mismatch";
    rejected(f.replay(), "mandate readback drift");
    f.remote.lock().unwrap().fail = "";
    success(f.replay());
    assert_eq!(f.remote.lock().unwrap().actions.len(), 2);
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_velocity_flag_rejects_activation_before_execution() {
    let f = Fixture::new().await;
    f.remote.lock().unwrap().fail = "missing_lock";
    rejected(f.poll(), "promotionVelocityLocked");
    assert!(!f.tmp.path().join("calls").exists());
    assert!(f.remote.lock().unwrap().actions.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_token_file_wins_over_environment_and_reloads_each_poll() {
    let f = Fixture::new().await;
    f.remote.lock().unwrap().fail = "rotate";
    success(
        f.poll_command()
            .env("FOUNDRY_TOKEN", "stale-env-test")
            .args(["--max-iterations", "2", "--interval-secs", "1"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        f.remote.lock().unwrap().poll_tokens,
        ["Bearer test-only", "Bearer rotated-test"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_receipts_keep_the_observed_config_and_replay_without_commands() {
    for (state, observed, operation, digest) in [
        ("SuspensionRequested", "suspended", "suspend", "a"),
        ("SuspensionRequested", "paused", "suspend", "a"),
        ("SuspensionRequested", "stopped", "suspend", "a"),
        ("RetirementRequested", "retired", "retire", "a"),
        ("RetirementRequested", "absent", "retire", "a"),
        ("RetirementRequested", "stopped", "retire", "a"),
        ("SuspensionRequested", "suspended", "suspend", "b"),
    ] {
        let f = Fixture::new().await;
        f.remote.lock().unwrap().state = state;
        f.remote.lock().unwrap().locked = true;
        f.host_observation(observed, &digest.repeat(64));
        let reports = report(f.poll());
        let doc: Value = serde_json::from_slice(&fs::read(f.file()).unwrap()).unwrap();
        assert_eq!(doc["receiptInput"]["payloadDigest"], digest.repeat(64));
        assert_ne!(doc["evidenceDigest"], doc["receiptInput"]["payloadDigest"]);
        let replay = report(f.replay());
        let expected = if operation == "retire" {
            "retired"
        } else {
            "suspended"
        };
        for actual in [&reports[0], &replay] {
            assert_eq!(actual["status"], expected, "{state} with {observed}");
            assert_eq!(actual["observedState"], expected, "{state} with {observed}");
        }
        assert_eq!(f.remote.lock().unwrap().actions.len(), 2);
        assert_eq!(
            fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
            format!("{operation}\nreadback\n")
        );
        if observed == "stopped" {
            assert_eq!(f.heartbeat()["observedState"], "suspended");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_without_an_observed_digest_never_reports_the_intended_config() {
    let f = Fixture::new().await;
    f.remote.lock().unwrap().state = "RetirementRequested";
    f.host_observation("retired", "");
    rejected(f.poll(), "observed configDigest");
    rejected(f.poll(), "unresolved V3 host execution");
    assert!(f.remote.lock().unwrap().actions.is_empty());
    assert_eq!(
        fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
        "retire\nreadback\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_activation_keeps_redacted_evidence_without_a_submittable_observation() {
    let missing_digest =
        json!({"mandateId": MANDATE, "observedState":"unknown", "token":"sensitive-test-value"})
            .to_string();
    for (readback, error) in [
        ("", "missing matching V3 host observation"),
        (
            "not JSON Bearer sensitive-test-value",
            "missing matching V3 host observation",
        ),
        (missing_digest.as_str(), "observed configDigest"),
    ] {
        let f = Fixture::new().await;
        fs::write(
            f.tmp.path().join("hostctl"),
            r#"#!/bin/sh
echo "$1" >> "$2"
if [ "$1" = activate ]; then
  echo 'failed activation Bearer sensitive-test-value'
  echo '{"error":"host refused","token":"sensitive-test-value"}' >&2
  exit 19
fi
cat host-output
echo 'readback unavailable Bearer sensitive-test-value' >&2
exit 5
"#,
        )
        .unwrap();
        fs::write(f.tmp.path().join("host-output"), readback).unwrap();
        rejected(f.poll(), error);
        let evidence = f.assert_diagnostic();
        assert_eq!(evidence["commandStdout"], "failed activation [REDACTED]");
        assert_eq!(evidence["commandStderr"], r#"{"error":"host refused"}"#);
        assert_eq!(evidence["readbackExitCode"], 5);
        assert_eq!(
            evidence["readbackStderr"],
            "readback unavailable [REDACTED]"
        );
        let expected = match readback {
            "" => String::new(),
            s if s.starts_with("not JSON") => "not JSON [REDACTED]".into(),
            _ => json!({"mandateId": MANDATE, "observedState":"unknown"}).to_string(),
        };
        assert_eq!(evidence["readbackStdout"], expected);

        f.assert_once();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readback_spawn_failure_preserves_the_primary_result() {
    let f = Fixture::new().await;
    f.disable_readback();
    fs::write(
        f.tmp.path().join("hostctl"),
        r#"#!/bin/sh
echo "$1" >> "$2"
echo 'failed activation Bearer sensitive-test-value'
echo '{"error":"host refused","token":"sensitive-test-value"}' >&2
exit 19
"#,
    )
    .unwrap();

    rejected(f.poll(), "failed to spawn allowlisted command");
    let evidence = f.assert_diagnostic();
    assert_eq!(evidence["commandStdout"], "failed activation [REDACTED]");
    assert_eq!(evidence["commandStderr"], r#"{"error":"host refused"}"#);
    assert!(evidence["readbackExitCode"].is_null());
    let error = evidence["readbackSpawnError"].as_str().unwrap();
    assert!(
        error.contains("failed to spawn allowlisted command") && error.contains("missing-readback")
    );
    assert_eq!(
        fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
        "activate\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_output_preserves_bounded_redacted_diagnostics() {
    let f = Fixture::new().await;
    let body = "证".repeat(1_400_000);
    let original = format!("out Bearer sensitive-test-value {body} tail\n");
    let redacted = format!("out [REDACTED] {body} tail\n");
    fs::write(f.tmp.path().join("large"), &original).unwrap();
    fs::write(
        f.tmp.path().join("hostctl"),
        r#"#!/bin/sh
echo "$1" >> "$2"
if [ "$1" = activate ]; then
  cat large
  cat large >&2
  exit 19
fi
cat host-output
"#,
    )
    .unwrap();

    rejected(f.poll(), "V3 receipt exceeds replay size limit");
    let evidence = f.assert_diagnostic();
    for name in ["commandStdout", "commandStderr"] {
        let stream = &evidence[name];
        assert_eq!(stream["truncated"], true);
        assert_eq!(stream["originalBytes"], original.len());
        assert_eq!(stream["redactedBytes"], redacted.len());
        assert_eq!(stream["sha256"], sha256_bytes(redacted.as_bytes()));
        let preview = stream["preview"].as_str().unwrap();
        assert!(preview.starts_with("out [REDACTED] ") && redacted.starts_with(preview));
        assert!(preview.len() <= 64 * 1024);
    }
    assert_eq!(evidence["readbackExitCode"], 0);
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayable_receipt_keeps_the_complete_stream_above_the_preview_limit() {
    let f = Fixture::new().await;
    let output = "diagnostic line\n".repeat(5_000);
    fs::write(f.tmp.path().join("details"), &output).unwrap();
    fs::write(
        f.tmp.path().join("hostctl"),
        r#"#!/bin/sh
echo "$1" >> "$2"
if [ "$1" = activate ]; then cat details; else cat host-output; fi
"#,
    )
    .unwrap();
    success(f.poll());
    let doc: Value = serde_json::from_slice(&fs::read(f.file()).unwrap()).unwrap();
    assert_eq!(doc["evidence"]["commandStdout"], output.trim());
    success(f.replay());
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sensitive_json_keys_do_not_erase_spawn_failure_diagnostics() {
    let f = Fixture::new().await;
    f.disable_readback();
    let output = r#"{"10.0.0.1":"timeout"}"#;
    assert_eq!(output.len(), 22);
    fs::write(f.tmp.path().join("host-output"), output).unwrap();
    fs::write(
        f.tmp.path().join("hostctl"),
        r#"#!/bin/sh
echo "$1" >> "$2"
cat host-output
echo '{"details":[{"Bearer sensitive-test-value":"refused"}]}' >&2
exit 19
"#,
    )
    .unwrap();
    rejected(f.poll(), "failed to spawn allowlisted command");
    let evidence = f.assert_diagnostic();
    assert_eq!(evidence["commandStdout"], r#"{"[REDACTED]":"timeout"}"#);
    assert_eq!(
        evidence["commandStderr"],
        r#"{"details":[{"[REDACTED]":"refused"}]}"#
    );
    assert!(evidence["readbackSpawnError"]
        .as_str()
        .unwrap()
        .contains("missing-readback"));
    assert_eq!(
        fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
        "activate\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sensitive_json_keys_do_not_erase_oversized_diagnostics() {
    let f = Fixture::new().await;
    let payload = "x".repeat(4 * 1024 * 1024 - 5);
    let original = json!([{"10.0.0.1":"timeout"}, payload]).to_string();
    assert_eq!(original.len(), 4_194_326);
    let redacted = json!([{"[REDACTED]":"timeout"}, payload]).to_string();
    f.fail_activation_with(&original);
    rejected(f.poll(), "V3 receipt exceeds replay size limit");
    let evidence = f.assert_diagnostic();
    let stream = &evidence["commandStdout"];
    assert_eq!(stream["originalBytes"], original.len());
    assert_eq!(stream["truncated"], true);
    assert_eq!(stream["sha256"], sha256_bytes(redacted.as_bytes()));
    assert_eq!(stream["preview"], &redacted[..64 * 1024]);
    assert_eq!(evidence["commandStderr"], "host refused");
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsafe_preview_replaces_only_that_stream_and_never_authorizes_a_receipt() {
    let f = Fixture::new().await;
    // The complete dotted sequence is not an address. Cutting at 64 KiB exposes one.
    let output = format!("{}10.0.0.1.5", "x".repeat(64 * 1024 - "10.0.0.1".len()));
    f.fail_activation_with(&output);
    rejected(f.poll(), "redaction violation");
    let evidence = f.assert_diagnostic();
    let stream = &evidence["commandStdout"];
    assert_eq!(stream["originalBytes"], output.len());
    assert_eq!(stream["truncated"], true);
    assert_eq!(stream["preview"], "[REDACTED]");
    assert_eq!(stream["sha256"], sha256_bytes(output.as_bytes()));
    assert_eq!(evidence["commandStderr"], "host refused");
    assert_eq!(evidence["readbackExitCode"], 0);
    f.assert_once();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn colliding_redacted_keys_survive_in_non_replayable_diagnostics() {
    let mut stream_digests = Vec::new();
    let mut evidence_digests = Vec::new();
    for (input, expected) in [
        (
            json!({"10.0.0.1":"timeout","10.0.0.2":"healthy"}),
            json!({"[REDACTED]":"timeout","[REDACTED]#2":"healthy"}),
        ),
        (
            json!({"10.0.0.1":"refused","10.0.0.2":"healthy"}),
            json!({"[REDACTED]":"refused","[REDACTED]#2":"healthy"}),
        ),
        (
            json!({"10.0.0.1":"timeout","[REDACTED]":"literal"}),
            json!({"[REDACTED]":"literal","[REDACTED]#2":"timeout"}),
        ),
    ] {
        let f = Fixture::new().await;
        f.fail_activation_with(&input.to_string());
        f.disable_readback();
        rejected(f.poll(), "failed to spawn allowlisted command");
        let evidence = f.assert_diagnostic();
        let stdout = evidence["commandStdout"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(stdout).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(f.tmp.path().join("calls")).unwrap(),
            "activate\n"
        );
        // Isolate the stream from the timestamp and loopback target in each checkpoint.
        stream_digests.push(sha256_bytes(stdout.as_bytes()));
        evidence_digests.push(sha256_bytes(&serde_json::to_vec(&evidence).unwrap()));
    }
    assert_ne!(stream_digests[0], stream_digests[1]);
    assert_ne!(evidence_digests[0], evidence_digests[1]);
}
