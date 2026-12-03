//! Phase 4 asynchronous, strictly off-hot-path Runtime Digital Twin exporter.
//!
//! Reads engine state via the same read-only `ExecutionControlHandle` snapshot seam
//! used by `hft-grpc-server` and emits `RecordRuntimeTwinSnapshot` actions to the
//! Monday V3 `/ontology` gateway. Transient gateway errors never block or pause trading.

use anyhow::{bail, ensure, Context, Result};
use engine::{ExecutionControlHandle, TradingMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinHandle;
use tracing::{info, warn};

static BOOT_NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

const MIN_EXPORT_INTERVAL_MS: u64 = 1_000;
const MAX_EXPORT_INTERVAL_MS: u64 = 300_000;
const EXPORT_HTTP_TIMEOUT_SECS: u64 = 3;
const MAX_TOKEN_FILE_BYTES: u64 = 8 * 1024;
const ONTOLOGY_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTwinExporterConfig {
    pub endpoint: String,
    pub token_file: PathBuf,
    pub instance_id: String,
    pub deployment_envelope_id: Option<String>,
    pub mode: String,
    pub policy_hash: String,
    pub interval_ms: u64,
}

impl RuntimeTwinExporterConfig {
    pub fn validate(&self) -> Result<reqwest::Url> {
        let url = reqwest::Url::parse(&self.endpoint).context("invalid ontology endpoint URL")?;
        ensure!(
            (url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
                && url.host_str().is_some()
                && url.path() == "/ontology"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "ontology gateway endpoint must be https:// or loopback http:// with exact path /ontology"
        );
        ensure!(
            self.token_file.is_absolute(),
            "ontology token file must be an absolute path"
        );
        ensure!(
            valid_instance_id(&self.instance_id),
            "invalid ontology runtime instance_id"
        );
        if let Some(env_id) = &self.deployment_envelope_id {
            ensure!(
                valid_instance_id(env_id),
                "invalid ontology deployment_envelope_id"
            );
        }
        ensure!(
            matches!(
                self.mode.as_str(),
                "quotes_only" | "paper" | "shadow" | "live_small"
            ),
            "unsupported runtime twin mode: {}",
            self.mode
        );
        ensure!(
            valid_sha256_hex(&self.policy_hash),
            "policy_hash must be 64 lowercase hex characters"
        );
        ensure!(
            (MIN_EXPORT_INTERVAL_MS..=MAX_EXPORT_INTERVAL_MS).contains(&self.interval_ms),
            "ontology export interval must be within {MIN_EXPORT_INTERVAL_MS}..={MAX_EXPORT_INTERVAL_MS} ms"
        );
        Ok(url)
    }
}

/// Matches `hft_ontology_schema::Rid::new` mutable/scoped object identity rules:
/// lowercase ASCII alphanumeric plus `:`, `_`, `-` (no uppercase letters or dots).
pub fn valid_instance_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains("..")
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b':' | b'_' | b'-')
        })
}

pub fn next_monotonic_revision(last_revision: i64, now_ms: i64) -> i64 {
    let min_next = last_revision.saturating_add(1).max(1);
    now_ms.max(min_next)
}

fn generate_boot_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = BOOT_NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hex::encode(&hasher.finalize()[..4])
}

pub fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn trading_mode_to_ontology_state(mode: TradingMode) -> &'static str {
    match mode {
        TradingMode::Normal => "active",
        TradingMode::Degraded => "degraded",
        TradingMode::Paused => "paused",
        TradingMode::Emergency => "emergency",
    }
}

fn read_private_token(path: &Path) -> Result<String> {
    let meta = std::fs::symlink_metadata(path).context("ontology token file inaccessible")?;
    ensure!(
        meta.file_type().is_file() && meta.len() <= MAX_TOKEN_FILE_BYTES,
        "ontology token file must be a bounded regular file (symlinks rejected)"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "ontology token file must be owner-only (0600)"
        );
    }
    let raw = std::fs::read_to_string(path).context("failed to read ontology token file")?;
    let token = raw.trim().to_owned();
    ensure!(
        (32..=4096).contains(&token.len()),
        "ontology capability token length out of bounds"
    );
    Ok(token)
}

#[derive(Clone)]
pub struct RuntimeTwinExporter {
    config: RuntimeTwinExporterConfig,
    endpoint: reqwest::Url,
    client: reqwest::Client,
    instance_tag: String,
    boot_nonce: String,
}

impl RuntimeTwinExporter {
    pub fn new(config: RuntimeTwinExporterConfig) -> Result<Self> {
        let endpoint = config.validate()?;
        // Verify token file is present, private, and well-formed at startup.
        read_private_token(&config.token_file)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(EXPORT_HTTP_TIMEOUT_SECS))
            .build()
            .context("failed to initialize runtime twin HTTP client")?;
        let instance_digest = Sha256::digest(config.instance_id.as_bytes());
        let instance_tag = hex::encode(&instance_digest[..8]);
        let boot_nonce = generate_boot_nonce();
        Ok(Self {
            config,
            endpoint,
            client,
            instance_tag,
            boot_nonce,
        })
    }

    pub fn config(&self) -> &RuntimeTwinExporterConfig {
        &self.config
    }

    /// Construct the wire JSON matching `OntologyToolRequest::ActionApply` for
    /// `ActionParams::RecordRuntimeTwinSnapshot`.
    pub fn build_action_request(
        &self,
        state: &str,
        revision: i64,
        observed_at_ms: i64,
    ) -> Result<Value> {
        ensure!(
            matches!(state, "active" | "degraded" | "paused" | "emergency"),
            "invalid ontology runtime state: {state}"
        );
        ensure!(revision >= 0 && observed_at_ms >= 0, "negative revision/ts");
        let idempotency_key = format!(
            "rt-twin:{}:{}:{revision}",
            self.instance_tag, self.boot_nonce
        );
        ensure!(
            idempotency_key.len() <= 128,
            "runtime twin idempotency_key exceeds 128 bytes"
        );
        Ok(json!({
            "method": "ontology.action.apply",
            "request": {
                "schema": ONTOLOGY_SCHEMA_VERSION,
                "idempotency_key": idempotency_key,
                "expected_revisions": {},
                "params": {
                    "action": "record_runtime_twin_snapshot",
                    "snapshot": {
                        "instance_id": self.config.instance_id,
                        "deployment_envelope_id": self.config.deployment_envelope_id,
                        "mode": self.config.mode,
                        "state": state,
                        "policy_hash": self.config.policy_hash,
                        "revision": revision,
                        "observed_at_ms": observed_at_ms,
                    }
                }
            }
        }))
    }

    /// Emit one read-only Runtime Digital Twin snapshot to the `/ontology` gateway,
    /// reloading the private broker token file on every call so revocation/rotation applies live.
    pub async fn export_snapshot(
        &self,
        state: &str,
        revision: i64,
        observed_at_ms: i64,
    ) -> Result<()> {
        let token = read_private_token(&self.config.token_file)?;
        let body = self.build_action_request(state, revision, observed_at_ms)?;
        let resp = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("ontology gateway unavailable"))?;
        if !resp.status().is_success() {
            bail!(
                "ontology gateway rejected runtime twin snapshot with HTTP {}",
                resp.status().as_u16()
            );
        }
        Ok(())
    }
}

/// Spawn the asynchronous, read-only Runtime Digital Twin exporter off the trading hot path.
/// Transient gateway outages log warnings and never disrupt or pause execution.
pub fn spawn_runtime_twin_exporter(
    control: ExecutionControlHandle,
    exporter: RuntimeTwinExporter,
) -> JoinHandle<()> {
    let interval_ms = exporter.config.interval_ms;
    info!(
        instance_id = %exporter.config.instance_id,
        mode = %exporter.config.mode,
        interval_ms,
        "starting asynchronous off-hot-path Ontology RuntimeTwinExporter"
    );
    tokio::spawn(async move {
        let engine_arc = control.engine();
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut revision: i64 = 0;

        loop {
            interval.tick().await;
            let (is_running, trading_mode) = {
                let engine = engine_arc.lock().await;
                let stats = engine.get_statistics();
                (stats.is_running, engine.trading_mode())
            };
            if !is_running {
                info!(
                    instance_id = %exporter.config.instance_id,
                    "runtime engine stopped; exiting Ontology RuntimeTwinExporter"
                );
                break;
            }
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .unwrap_or(0);
            revision = next_monotonic_revision(revision, now_ms);
            let state = trading_mode_to_ontology_state(trading_mode);
            if let Err(err) = exporter.export_snapshot(state, revision, now_ms).await {
                warn!(
                    instance_id = %exporter.config.instance_id,
                    revision,
                    error = %err,
                    "ontology runtime twin export failed (non-fatal; trading unaffected)"
                );
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn make_private_token_file(dir: &Path, name: &str, token: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, token).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    #[test]
    fn config_rejects_non_loopback_http_wrong_path_and_insecure_token() {
        let tmp = tempfile::tempdir().unwrap();
        let token = "runtime-twin-exporter-token-0123456789abcdef";
        let token_path = make_private_token_file(tmp.path(), "twin.token", token);
        let policy_hash = "a".repeat(64);

        let base = RuntimeTwinExporterConfig {
            endpoint: "http://127.0.0.1:8082/ontology".into(),
            token_file: token_path.clone(),
            instance_id: "binance:shadow:inst-01".into(),
            deployment_envelope_id: Some("deploy-01".into()),
            mode: "shadow".into(),
            policy_hash: policy_hash.clone(),
            interval_ms: 5_000,
        };
        assert!(RuntimeTwinExporter::new(base.clone()).is_ok());

        let mut ipv6_loopback = base.clone();
        ipv6_loopback.endpoint = "http://[::1]:8082/ontology".into();
        assert!(RuntimeTwinExporter::new(ipv6_loopback).is_ok());

        let mut non_loopback = base.clone();
        non_loopback.endpoint = "http://10.0.0.5:8082/ontology".into();
        assert!(RuntimeTwinExporter::new(non_loopback).is_err());

        let mut wrong_path = base.clone();
        wrong_path.endpoint = "http://127.0.0.1:8082/research".into();
        assert!(RuntimeTwinExporter::new(wrong_path).is_err());

        let mut bad_hash = base.clone();
        bad_hash.policy_hash = "not-a-sha256".into();
        assert!(RuntimeTwinExporter::new(bad_hash).is_err());

        // Uppercase letters and dots must be rejected to match Ontology Rid::new rules.
        let mut uppercase_id = base.clone();
        uppercase_id.instance_id = "Runtime-01".into();
        assert!(RuntimeTwinExporter::new(uppercase_id).is_err());

        let mut dotted_id = base.clone();
        dotted_id.instance_id = "runtime.prod".into();
        assert!(RuntimeTwinExporter::new(dotted_id).is_err());

        let mut dotted_env = base.clone();
        dotted_env.deployment_envelope_id = Some("Env.01".into());
        assert!(RuntimeTwinExporter::new(dotted_env).is_err());

        // Restart-safe monotonic revisions and distinct per-boot idempotency keys.
        let first_boot = RuntimeTwinExporter::new(base.clone()).unwrap();
        let second_boot = RuntimeTwinExporter::new(base.clone()).unwrap();
        let r1 = next_monotonic_revision(0, 1_700_000_001_000);
        let r2 = next_monotonic_revision(r1, 1_700_000_001_000);
        assert_eq!(r1, 1_700_000_001_000);
        assert_eq!(r2, 1_700_000_001_001);
        let req_a = first_boot.build_action_request("active", r1, r1).unwrap();
        let req_b = second_boot.build_action_request("active", r1, r1).unwrap();
        assert_ne!(
            req_a["request"]["idempotency_key"],
            req_b["request"]["idempotency_key"]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let world_readable = tmp.path().join("public.token");
            std::fs::write(&world_readable, token).unwrap();
            std::fs::set_permissions(&world_readable, std::fs::Permissions::from_mode(0o644))
                .unwrap();
            let mut insecure = base.clone();
            insecure.token_file = world_readable;
            assert!(RuntimeTwinExporter::new(insecure).is_err());

            let symlink_path = tmp.path().join("link.token");
            std::os::unix::fs::symlink(&token_path, &symlink_path).unwrap();
            let mut sym_cfg = base;
            sym_cfg.token_file = symlink_path;
            assert!(RuntimeTwinExporter::new(sym_cfg).is_err());
        }
    }

    #[tokio::test]
    async fn exporter_posts_exact_ontology_action_wire_payload_and_handles_http_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let token = "runtime-twin-exporter-token-0123456789abcdef";
        let token_path = make_private_token_file(tmp.path(), "twin.token", token);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = captured.clone();

        let server = tokio::spawn(async move {
            for (idx, status_line) in ["HTTP/1.1 200 OK", "HTTP/1.1 503 Service Unavailable"]
                .into_iter()
                .enumerate()
            {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                captured_srv.lock().unwrap().push(raw);
                let body = if idx == 0 {
                    r#"{"status":"settled"}"#
                } else {
                    r#"{"error":"busy"}"#
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let exporter = RuntimeTwinExporter::new(RuntimeTwinExporterConfig {
            endpoint: format!("http://{addr}/ontology"),
            token_file: token_path,
            instance_id: "binance:shadow:inst-live-1".into(),
            deployment_envelope_id: Some("env-2026-12".into()),
            mode: "shadow".into(),
            policy_hash: "b".repeat(64),
            interval_ms: 5_000,
        })
        .unwrap();

        exporter
            .export_snapshot("active", 1, 1_700_000_001_000)
            .await
            .unwrap();
        let err = exporter
            .export_snapshot("degraded", 2, 1_700_000_006_000)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("503"));

        server.await.unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].starts_with("POST /ontology HTTP/1.1"));
        assert!(reqs[0].contains(&format!("authorization: Bearer {token}")));
        let body_json: Value =
            serde_json::from_str(reqs[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body_json["method"], "ontology.action.apply");
        assert_eq!(
            body_json["request"]["params"]["action"],
            "record_runtime_twin_snapshot"
        );
        assert_eq!(
            body_json["request"]["params"]["snapshot"]["instance_id"],
            "binance:shadow:inst-live-1"
        );
        assert_eq!(
            body_json["request"]["params"]["snapshot"]["state"],
            "active"
        );
        assert_eq!(body_json["request"]["params"]["snapshot"]["revision"], 1);
    }
}
