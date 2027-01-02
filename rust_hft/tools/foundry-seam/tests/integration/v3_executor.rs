//! Loopback Foundry and an instrumented host executable. No external credentials or host actions.
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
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
    actions: Vec<Value>,
    receipts_dir: PathBuf,
    reads: usize,
}

type Shared = Arc<Mutex<Remote>>;

async fn query(State(state): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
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
    if query["where"]
        .get("state")
        .is_some_and(|s| s != "Activating")
    {
        return Json(json!({"items":[]}));
    }
    let mut mandate = json!({
        "mandateId":MANDATE,"state":"Activating","revision":"7","environment":"shadow",
        "configDigest":"a".repeat(64),"programRef":"src:program:1",
        "portfolioRef":"src:portfolio:1","riskPolicyRef":"gov:risk:1"
    });
    if remote.confirmed {
        mandate["state"] = json!("ShadowProbing");
        mandate["revision"] = json!("8");
        let receipt = remote.receipt.as_ref().unwrap();
        mandate["lastReceiptRef"] = receipt["receiptId"].clone();
        mandate["observedState"] = json!("active");
        mandate["observedDigest"] = mandate["configDigest"].clone();
        mandate["syncDriftStatus"] = json!("in_sync");
        if remote.fail == "digest_mismatch" {
            mandate["observedDigest"] = receipt["payloadDigest"].clone();
            mandate["syncDriftStatus"] = json!("digest_mismatch");
        }
    } else if remote.fail == "drift" {
        mandate["revision"] = json!("9");
    }
    Json(json!({"items":[mandate]}))
}

async fn function(State(state): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let locked = state.lock().unwrap().locked;
    let result = match body["function"].as_str().unwrap() {
        "InspectMandateReadiness" => json!({
            "mandateId":MANDATE,"state":"Activating","upstreamHealthy":true,
            "riskPolicyValid":true,"ledgerReconciled":true,"blockingReviewCount":0,
            "driftFree":true,"heartbeatStale":false,"governanceOnly":true,
            "promotionVelocityLocked":locked,"hasSealedEvaluation":false
        }),
        "CompileMandateToRustBundle" => json!({
            "schemaVersion":"monday.ontology_compiled_bundle.v3_1","mandateId":MANDATE,
            "programId":"src:program:1","environment":"shadow","rustExecutionArchetype":"TargetExposure",
            "compatible":true,"configDigest":"a".repeat(64),"hardRiskEnvelope":{"allowLiveExecution":false}
        }),
        other => panic!("unexpected function {other}"),
    };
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
        "RecordMandateActivated" => {
            assert_eq!(
                body["input"]["receipt"]["id"],
                remote.receipt.as_ref().unwrap()["receiptId"]
            );
            assert_eq!(body["input"]["mandate"]["id"], MANDATE);
            remote.confirmed = remote.fail != "missing_confirmation";
        }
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
        let tmp = tempfile::tempdir().unwrap();
        let receipts_dir = tmp.path().join("receipts");
        fs::create_dir(&receipts_dir).unwrap();
        let remote = Arc::new(Mutex::new(Remote {
            receipts_dir,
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
        fs::write(&script, format!(
            "#!/bin/sh\necho \"$1\" >> \"$2\"\necho '{{\"mandateId\":\"{MANDATE}\",\"observedState\":\"active\",\"configDigest\":\"{}\",\"token\":\"sensitive-test-value\"}}'\n",
            "a".repeat(64)
        )).unwrap();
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
        Self { tmp, remote, url }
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

    fn poll(&self) -> Output {
        self.command("poll-v3")
            .args([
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
                "--interval-secs",
                "10",
                "--once",
            ])
            .output()
            .unwrap()
    }

    fn file(&self) -> PathBuf {
        let digest = sha256_bytes(format!("{MANDATE}\0{}\0activate", 7).as_bytes());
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
    assert!(!output.status.success() && err.contains(reason), "{err}");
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
    assert!(!String::from_utf8_lossy(&original).contains("sensitive-test-value"));
    let doc: Value = serde_json::from_slice(&original).unwrap();
    let mut evidence = doc["evidence"].clone();
    evidence.sort_all_objects();
    assert_eq!(doc["schemaVersion"], "monday-v3-mandate-receipt/v1");
    assert_eq!(
        doc["receiptInput"]["payloadDigest"],
        sha256_bytes(&serde_json::to_vec(&evidence).unwrap())
    );
    assert_ne!(
        doc["receiptInput"]["payloadDigest"],
        evidence["configDigest"]
    );
    rejected(f.poll(), "receipt path occupied");
    let before = f.remote.lock().unwrap().reads;
    for pointer in [
        "/schemaVersion",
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
async fn successful_poll_posts_and_reads_back_once() {
    let f = Fixture::new().await;
    success(f.poll());
    f.remote.lock().unwrap().fail = "digest_mismatch";
    rejected(f.replay(), "activation readback drift");
    f.remote.lock().unwrap().fail = "";
    success(f.replay());
    assert_eq!(f.remote.lock().unwrap().actions.len(), 2);
    f.assert_once();
}
