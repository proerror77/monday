//! Immutable V3 host evidence. Rebuild every action from the evidence on replay.

use super::{
    hydrate_v3_mandate_intent, is_source_mirror_key, parse_mandate, v3_external_id, v3_receipt_id,
    verify_v3_mandate_before_execution, HostReadbackObservation, MandateIntentKind,
    V3ExecuteMandateReport, V3_RECEIPT_SCHEMA,
};
use crate::executor::{
    lock_receipt_directory, types::MAX_FILE_BYTES, FoundryHttpClient, FoundryTargetConfig,
};
use crate::redact::{assert_no_secrets, assert_no_secrets_str, REDACTED};
use crate::seam_schema::{is_sha256_hex, is_valid_ontology_key, sanitize_key_fragment};
use crate::SeamError;
use chrono::DateTime;
use hft_fs_safety::{
    ensure_real_directory, read_regular_at, sha256_bytes, write_atomic_noclobber,
    write_atomic_replace, WritePolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Evidence {
    pub mandate_id: String,
    pub revision: String,
    pub kind: MandateIntentKind,
    pub environment: String,
    pub config_digest: String,
    pub target_digest: String,
    pub provider_ref: String,
    pub compute_endpoint_resource_id: String,
    pub verified_source: String,
    pub observed_at: String,
    pub bundle_path: PathBuf,
    pub command_exit_code: i32,
    pub command_stdout: String,
    pub command_stderr: String,
    pub readback_exit_code: Option<i32>,
    pub readback_stdout: String,
    pub readback_stderr: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Receipt {
    schema_version: String,
    mandate_id: String,
    revision: String,
    receipt_id: String,
    confirmation_action: String,
    evidence: Evidence,
    evidence_digest: String,
    receipt_input: Value,
}

pub(super) fn target_digest(target: &FoundryTargetConfig) -> String {
    sha256_bytes(
        format!(
            "{}\0{}\0{}",
            target.base_url, target.organization, target.ontology
        )
        .as_bytes(),
    )
}

pub(super) fn sequence(revision: &str) -> Result<u64, SeamError> {
    revision
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == revision)
        .ok_or_else(|| SeamError::Validation("invalid TradingMandate revision".into()))
}

impl Evidence {
    fn observation(&self) -> Option<HostReadbackObservation> {
        serde_json::from_str(&self.readback_stdout).ok()
    }

    fn outcome(&self) -> Result<(&'static str, &'static str, &'static str), SeamError> {
        let readback_code = self.readback_exit_code.ok_or_else(|| {
            SeamError::Validation("V3 receipt requires a completed readback".into())
        })?;
        let observation = self.observation();
        let success = self.command_exit_code == 0
            && readback_code == 0
            && observation
                .as_ref()
                .is_some_and(|o| o.mandate_id == self.mandate_id);
        let state = observation
            .as_ref()
            .map(|o| o.observed_state.to_ascii_lowercase())
            .unwrap_or_default();
        match self.kind {
            MandateIntentKind::Activating => {
                if success
                    && state == "active"
                    && observation.as_ref().and_then(|o| o.config_digest.as_ref())
                        == Some(&self.config_digest)
                {
                    let terminal = match self.environment.as_str() {
                        "shadow" => "ShadowProbing",
                        "paper" => "PaperSimulating",
                        "live" | "live_small" => "LiveGuarded",
                        _ => {
                            return Err(SeamError::Validation(
                                "unknown activation environment".into(),
                            ))
                        }
                    };
                    Ok(("activated", "RecordMandateActivated", terminal))
                } else {
                    Ok((
                        "activation_failed",
                        "RecordMandateActivationFailed",
                        "ActivationFailed",
                    ))
                }
            }
            MandateIntentKind::SuspensionRequested
                if success && matches!(state.as_str(), "suspended" | "paused" | "stopped") =>
            {
                Ok(("suspended", "RecordMandateSuspended", "Suspended"))
            }
            MandateIntentKind::RetirementRequested
                if success && matches!(state.as_str(), "retired" | "absent" | "stopped") =>
            {
                Ok(("retired", "RecordMandateRetired", "Retired"))
            }
            _ => Err(SeamError::Executor(
                "host command and readback did not confirm the stop".into(),
            )),
        }
    }

    fn input(&self) -> Result<Value, SeamError> {
        let (status, _, _) = self.outcome()?;
        DateTime::parse_from_rfc3339(&self.observed_at)
            .map_err(|_| SeamError::Validation("invalid V3 evidence timestamp".into()))?;
        let operation = format!("monday-executor:{}", self.kind.operation_name());
        // Solution copies payloadDigest to observedDigest, including on suspend and retire.
        let observation = self
            .observation()
            .filter(|o| o.mandate_id == self.mandate_id)
            .ok_or_else(|| SeamError::Validation("missing matching V3 host observation".into()))?;
        let observed_digest = observation
            .config_digest
            .as_deref()
            .filter(|d| is_sha256_hex(d))
            .ok_or_else(|| {
                SeamError::Validation("missing or invalid observed configDigest".into())
            })?;
        let external = observation
            .external_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| v3_external_id(&self.mandate_id, &self.revision));
        Ok(json!({
            "receiptId": v3_receipt_id(&self.mandate_id, &self.revision, self.kind),
            "title": format!("{operation} {} ({status})", self.mandate_id),
            "mandateRef": self.mandate_id,
            "operationId": operation,
            "externalId": external,
            "providerRef": self.provider_ref,
            "computeEndpointResourceId": self.compute_endpoint_resource_id,
            "status": status,
            "sequence": sequence(&self.revision)?,
            "observedAt": self.observed_at,
            "payloadDigest": observed_digest,
            "verifiedSource": self.verified_source,
        }))
    }
}

fn evidence_digest(evidence: &mut Value) -> Result<String, SeamError> {
    evidence.sort_all_objects();
    Ok(sha256_bytes(&serde_json::to_vec(evidence)?))
}

// The pending checkpoint may abbreviate streams. A replayable receipt never does.
#[derive(Default)]
pub(super) struct Diagnostics {
    previews: serde_json::Map<String, Value>,
    stream_sizes: Vec<(&'static str, usize)>,
    oversized: bool,
}

impl Diagnostics {
    pub(super) fn capture(&mut self, field: &'static str, bytes: &[u8]) -> String {
        self.stream_sizes.push((field, bytes.len()));
        // Four streams and one spawn error fit even with six-byte JSON escapes.
        const PREVIEW_BYTES: usize = 64 * 1024;
        let text = super::redact_host_output(&String::from_utf8_lossy(bytes));
        let oversized = bytes.len() as u64 > MAX_FILE_BYTES || text.len() as u64 > MAX_FILE_BYTES;
        if text.len() > PREVIEW_BYTES || oversized {
            let preview = &text[..text.floor_char_boundary(PREVIEW_BYTES)];
            self.previews.insert(
                field.into(),
                json!({
                    "truncated": true,
                    "originalBytes": bytes.len(),
                    "redactedBytes": text.len(),
                    "sha256": sha256_bytes(text.as_bytes()),
                    "preview": preview,
                }),
            );
            if oversized {
                // Never copy an oversized stream into the serialized evidence.
                self.oversized = true;
                return preview.to_owned();
            }
        }
        text.trim().to_owned()
    }
}

fn checked_bytes(document: &impl Serialize) -> Result<Vec<u8>, SeamError> {
    let encoded = serde_json::to_string(document)?;
    if encoded.len() as u64 > MAX_FILE_BYTES {
        return Err(SeamError::Validation(
            "V3 receipt exceeds replay size limit".into(),
        ));
    }
    assert_no_secrets_str(&encoded, "V3 receipt")?;
    Ok(encoded.into_bytes())
}

fn checkpoint_bytes(receipt_id: &str, local: &mut Value) -> Result<(Vec<u8>, String), SeamError> {
    let digest = evidence_digest(local)?;
    let checkpoint = json!({
        "schemaVersion": "monday-v3-mandate-evidence/v1",
        "receiptId": receipt_id,
        "replayable": false,
        "evidenceDigest": digest,
        "evidence": local,
    });
    Ok((checked_bytes(&checkpoint)?, digest))
}

// Truncation or JSON escaping can introduce a new match at a preview boundary.
// Keep the exit codes even if only a placeholder is safe for a particular stream.
fn safe_diagnostics(mut local: Value, streams: &[(&str, usize)]) -> Value {
    let mut safe = local.clone();
    for &(field, _) in streams {
        safe[field] = Value::Null;
    }
    if checked_bytes(&safe).is_err() {
        // Even unsafe host metadata must not erase the process results.
        safe = json!({
            "commandExitCode": local["commandExitCode"],
            "readbackExitCode": local["readbackExitCode"],
        });
    }
    for &(field, bytes) in streams {
        safe[field] = local[field].take();
        if checked_bytes(&safe).is_err() {
            // Abbreviated streams already carry both lengths and the full stream digest.
            if safe[field].is_string() {
                safe[field] = json!({"originalBytes": bytes, "truncated": false});
            }
            safe[field]["preview"] = Value::String(REDACTED.into());
        }
    }
    safe
}

impl Receipt {
    pub(super) fn persist(
        evidence: Evidence,
        pending: &Path,
        path: &Path,
        policy: WritePolicy,
        mut diagnostics: Diagnostics,
        readback_error: Option<SeamError>,
    ) -> Result<Self, SeamError> {
        let receipt_id = v3_receipt_id(&evidence.mandate_id, &evidence.revision, evidence.kind);
        // Replace the exclusive marker before returning any readback or size error.
        let mut local = serde_json::to_value(&evidence)?;
        if let Some(error) = &readback_error {
            local["readbackSpawnError"] = Value::String(
                diagnostics.capture("readbackSpawnError", error.to_string().as_bytes()),
            );
        }
        let abbreviated = !diagnostics.previews.is_empty();
        for (name, preview) in diagnostics.previews {
            local[name] = preview;
        }
        let (bytes, checkpoint_digest) = match checkpoint_bytes(&receipt_id, &mut local) {
            Ok(checkpoint) => checkpoint,
            Err(error @ SeamError::RedactionViolation(_)) => {
                let mut safe = safe_diagnostics(local, &diagnostics.stream_sizes);
                let (bytes, _) = checkpoint_bytes(&receipt_id, &mut safe)?;
                write_atomic_replace(pending, &bytes, policy)?;
                return Err(readback_error.unwrap_or(error));
            }
            Err(error) => return Err(error),
        };
        write_atomic_replace(pending, &bytes, policy)?;
        if let Some(error) = readback_error {
            return Err(error);
        }
        if diagnostics.oversized {
            return Err(SeamError::Validation(
                "V3 receipt exceeds replay size limit".into(),
            ));
        }

        let (_, action, _) = evidence.outcome()?;
        let receipt = Self {
            schema_version: V3_RECEIPT_SCHEMA.into(),
            mandate_id: evidence.mandate_id.clone(),
            revision: evidence.revision.clone(),
            receipt_id,
            confirmation_action: action.into(),
            evidence_digest: if abbreviated {
                evidence_digest(&mut serde_json::to_value(&evidence)?)?
            } else {
                checkpoint_digest
            },
            receipt_input: evidence.input()?,
            evidence,
        };
        write_atomic_noclobber(path, &checked_bytes(&receipt)?, policy)?;
        std::fs::remove_file(pending).map_err(|e| SeamError::Io(e.to_string()))?;
        Ok(receipt)
    }

    // Exact comparison includes the digest, namespace, operation, identity and confirmation.
    fn verify(&self, target: &FoundryTargetConfig, path: &Path) -> Result<(), SeamError> {
        let e = &self.evidence;
        if self.schema_version != V3_RECEIPT_SCHEMA
            || !is_valid_ontology_key(&self.mandate_id)
            || is_source_mirror_key(&self.mandate_id)
            || self.mandate_id.contains('/')
            || !is_sha256_hex(&e.config_digest)
            || e.target_digest != target_digest(target)
            || self.mandate_id != e.mandate_id
            || self.revision != e.revision
            || self.receipt_id != v3_receipt_id(&e.mandate_id, &e.revision, e.kind)
            || self.evidence_digest != evidence_digest(&mut serde_json::to_value(e)?)?
            || self.confirmation_action != e.outcome()?.1
            || self.receipt_input != e.input()?
            || path.file_name().and_then(|s| s.to_str())
                != Some(&format!("{}.json", sanitize_key_fragment(&self.receipt_id)))
        {
            return Err(SeamError::Validation(
                "V3 receipt schema, identity or evidence digest mismatch".into(),
            ));
        }
        assert_no_secrets(&serde_json::to_value(self)?, "V3 receipt")?;
        Ok(())
    }

    async fn recorded(&self, client: &FoundryHttpClient) -> Result<bool, SeamError> {
        let Some(actual) = client.find_receipt_properties(&self.receipt_id).await? else {
            return Ok(false);
        };
        if self
            .receipt_input
            .as_object()
            .expect("verified input")
            .iter()
            .any(|(k, v)| actual.get(k) != Some(v))
        {
            return Err(SeamError::Validation(
                "conflicting V3 Foundry receipt".into(),
            ));
        }
        Ok(true)
    }

    // Return false only for the exact actionable revision. Check activation gates before either write.
    async fn confirmed(
        &self,
        client: &FoundryHttpClient,
        allow_live: bool,
    ) -> Result<bool, SeamError> {
        let item = client
            .fetch_object("TradingMandate", "mandateId", &self.mandate_id)
            .await?;
        let properties = item.get("properties").unwrap_or(&item);
        let e = &self.evidence;
        if properties["configDigest"] != e.config_digest
            || properties["environment"] != e.environment
        {
            return Err(SeamError::Validation(
                "TradingMandate target changed".into(),
            ));
        }
        if properties["state"] == e.outcome()?.2 && properties["lastReceiptRef"] == self.receipt_id
        {
            let expected = match self.confirmation_action.as_str() {
                "RecordMandateActivated" => Some("active"),
                "RecordMandateSuspended" => Some("suspended"),
                "RecordMandateRetired" => Some("retired"),
                _ => None,
            };
            if let Some(state) = expected {
                if properties["observedState"] != state
                    || properties["observedDigest"] != self.receipt_input["payloadDigest"]
                    || properties["syncDriftStatus"] != "in_sync"
                {
                    return Err(SeamError::Validation("V3 mandate readback drift".into()));
                }
            }
            return Ok(true);
        }
        let current = parse_mandate(item)?;
        if current.revision != self.revision || current.state != e.kind.state_str() {
            return Err(SeamError::Validation(
                "TradingMandate revision or state changed".into(),
            ));
        }
        if self.confirmation_action == "RecordMandateActivated" {
            let intent = hydrate_v3_mandate_intent(client, current).await?;
            verify_v3_mandate_before_execution(&intent, allow_live)?;
        }
        Ok(false)
    }

    pub(super) async fn submit(
        &self,
        client: &FoundryHttpClient,
        path: &Path,
        allow_live: bool,
    ) -> Result<V3ExecuteMandateReport, SeamError> {
        let e = &self.evidence;
        let (recorded, mut confirmed) =
            tokio::try_join!(self.recorded(client), self.confirmed(client, allow_live))?;
        if confirmed && !recorded {
            return Err(SeamError::Validation("missing linked V3 receipt".into()));
        }
        if !recorded {
            client
                .apply_action(
                    "RecordExecutionReceipt",
                    self.receipt_input.clone(),
                    &format!("exec:v3:rcpt:{}", self.receipt_id),
                )
                .await?;
            let (present, linked) =
                tokio::try_join!(self.recorded(client), self.confirmed(client, allow_live))?;
            if !present {
                return Err(SeamError::Validation("V3 receipt was not recorded".into()));
            }
            confirmed = linked;
        }
        if !confirmed {
            client
                .apply_action(
                    &self.confirmation_action,
                    json!({
                        "mandate": {"type": "TradingMandate", "id": self.mandate_id},
                        "receipt": {"type": "ExecutionReceipt", "id": self.receipt_id},
                    }),
                    &format!("exec:v3:confirm:{}", self.receipt_id),
                )
                .await?;
            if !self.confirmed(client, allow_live).await? {
                return Err(SeamError::Validation(
                    "V3 mandate confirmation missing".into(),
                ));
            }
        }
        Ok(V3ExecuteMandateReport {
            mandate_id: self.mandate_id.clone(),
            revision: self.revision.clone(),
            environment: e.environment.clone(),
            operation_id: format!("monday-executor:{}", e.kind.operation_name()),
            receipt_id: self.receipt_id.clone(),
            config_digest: e.config_digest.clone(),
            bundle_path: e.bundle_path.clone(),
            receipt_path: path.to_owned(),
            status: e.outcome()?.0.into(),
            observed_state: e
                .observation()
                .map(|o| o.observed_state.to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".into()),
            confirmation_action: self.confirmation_action.clone(),
            submitted: true,
        })
    }
}

/// Resume only the Foundry writes. No host command or bundle input is accepted.
pub async fn replay_v3_receipt(
    path: &Path,
    target: &FoundryTargetConfig,
    allow_live: bool,
) -> Result<V3ExecuteMandateReport, SeamError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| SeamError::Validation("invalid V3 receipt path".into()))?;
    ensure_real_directory(dir)?;
    let writer = lock_receipt_directory(dir)?;
    let (bytes, _) = read_regular_at(&writer.0, name, MAX_FILE_BYTES)?;
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    receipt.verify(target, path)?;
    let client = FoundryHttpClient::new(target.clone())?;
    receipt.submit(&client, path, allow_live).await
}
