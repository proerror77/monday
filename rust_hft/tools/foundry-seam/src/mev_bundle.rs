//! Offline compiler, Ed25519 signer, and verifier translating MondayV3
//! `CompileMandateToRustBundle` (`monday.ontology_compiled_bundle.v3_1`) output into a
//! signed read-only Shadow searcher bundle (`monday.mev_shadow_bundle.v1`).
//!
//! Strictly fail-closed: refuses any incompatible bundle, non-`AtomicOnchain` archetype,
//! non-`shadow` environment, or `allowLiveExecution = true` risk envelope.

#![forbid(unsafe_code)]

use crate::bundle_sign::load_signing_key;
use crate::exporter::load_trusted_verifying_keys;
use crate::SeamError;
use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{Signature, Signer};
use hft_fs_safety::{read_bound_regular, write_json_atomic, WritePolicy};
use hft_governance_contracts::GovernanceError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MAX_BUNDLE_BYTES: u64 = 4 * 1024 * 1024;
const BSC_CHAIN_ID: u64 = 56;

pub const ONTOLOGY_COMPILED_BUNDLE_SCHEMA: &str = "monday.ontology_compiled_bundle.v3_1";
pub const MEV_SHADOW_BUNDLE_SCHEMA: &str = "monday.mev_shadow_bundle.v1";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OntologyHardRiskEnvelope {
    pub allow_live_execution: bool,
    #[serde(default)]
    pub max_order_notional_usd: Option<f64>,
    #[serde(default)]
    pub max_slippage_bps: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OntologyMevSearcherParams {
    pub principal_usd: f64,
    pub min_net_bps: f64,
    pub cex_fee_bps: f64,
    pub cex_slippage_bps: f64,
    pub max_cex_age_ms: u64,
    #[serde(default = "default_true")]
    pub research_only: bool,
    #[serde(default)]
    pub executable: bool,
}

fn default_true() -> bool {
    true
}

/// Subset of `CompileMandateToRustBundle` JSON validated during offline bundle signing.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OntologyCompiledBundle {
    pub schema_version: String,
    pub mandate_id: String,
    #[serde(default)]
    pub program_id: Option<String>,
    pub environment: String,
    pub rust_execution_archetype: String,
    pub compatible: bool,
    #[serde(default)]
    pub compatibility_issues: Vec<String>,
    pub config_digest: String,
    pub hard_risk_envelope: OntologyHardRiskEnvelope,
    #[serde(default)]
    pub mev_searcher_params: Option<OntologyMevSearcherParams>,
}

/// Canonical payload signed into `monday.mev_shadow_bundle.v1` and verified offline by `hft-mev-searcher`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MevShadowBundlePayload {
    pub mandate_id: String,
    pub program_id: String,
    pub config_digest: String,
    pub chain_id: u64,
    pub environment: String,
    pub principal_usd: f64,
    pub min_net_bps: f64,
    pub cex_fee_bps: f64,
    pub cex_slippage_bps: f64,
    pub max_cex_age_ms: u64,
    pub verify_crossed_ticks: bool,
    pub research_only: bool,
    pub executable: bool,
    pub issued_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
}

/// Signed Shadow searcher configuration bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedMevShadowBundle {
    pub schema_version: String,
    pub payload: MevShadowBundlePayload,
    pub bundle_digest: String,
    pub key_id: String,
    pub signature_hex: String,
}

#[derive(Debug, Clone)]
pub struct CompileV3MevBundleRequest {
    pub input_path: PathBuf,
    pub signing_key_path: PathBuf,
    pub key_id: String,
    pub output_path: PathBuf,
    pub chain_id: u64,
    pub ttl_seconds: i64,
    pub principal_usd: Option<f64>,
    pub min_net_bps: Option<f64>,
    pub cex_fee_bps: Option<f64>,
    pub cex_slippage_bps: Option<f64>,
    pub max_cex_age_ms: Option<u64>,
    pub verify_crossed_ticks: bool,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileV3MevBundleOutput {
    pub schema_version: String,
    pub mandate_id: String,
    pub program_id: String,
    pub config_digest: String,
    pub bundle_digest: String,
    pub key_id: String,
    pub verifying_key_hex: String,
    pub issued_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
    pub output_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyV3MevBundleOutput {
    pub verified: bool,
    pub schema_version: String,
    pub mandate_id: String,
    pub program_id: String,
    pub config_digest: String,
    pub bundle_digest: String,
    pub key_id: String,
    pub chain_id: u64,
    pub expires_at_utc: DateTime<Utc>,
}

pub fn compute_mev_shadow_bundle_digest(
    payload: &MevShadowBundlePayload,
) -> Result<String, SeamError> {
    let bytes = serde_json::to_vec(payload)?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn validate_payload(payload: &MevShadowBundlePayload) -> Result<(), SeamError> {
    if payload.mandate_id.trim().is_empty() {
        return Err(SeamError::Validation("mandate_id cannot be empty".into()));
    }
    if payload.program_id.trim().is_empty() {
        return Err(SeamError::Validation("program_id cannot be empty".into()));
    }
    if payload.config_digest.len() != 64
        || !payload
            .config_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(SeamError::Validation(
            "config_digest must be a 64-char lowercase SHA-256 hex digest".into(),
        ));
    }
    if payload.chain_id == 0 {
        return Err(SeamError::Validation("chain_id must be non-zero".into()));
    }
    if payload.environment != "shadow" {
        return Err(SeamError::Validation(format!(
            "mev shadow bundle requires environment='shadow', got '{}'",
            payload.environment
        )));
    }
    if !payload.research_only || payload.executable {
        return Err(SeamError::Validation(
            "mev shadow bundle must strictly enforce research_only=true and executable=false"
                .into(),
        ));
    }
    if !payload.principal_usd.is_finite()
        || payload.principal_usd <= 0.0
        || payload.principal_usd > 1_000_000.0
    {
        return Err(SeamError::Validation(format!(
            "principal_usd out of bounds: {}",
            payload.principal_usd
        )));
    }
    if !payload.min_net_bps.is_finite()
        || payload.min_net_bps < 0.0
        || payload.min_net_bps > 10_000.0
    {
        return Err(SeamError::Validation(format!(
            "min_net_bps out of bounds: {}",
            payload.min_net_bps
        )));
    }
    if !payload.cex_fee_bps.is_finite()
        || payload.cex_fee_bps < 0.0
        || payload.cex_fee_bps > 1_000.0
    {
        return Err(SeamError::Validation(format!(
            "cex_fee_bps out of bounds: {}",
            payload.cex_fee_bps
        )));
    }
    if !payload.cex_slippage_bps.is_finite()
        || payload.cex_slippage_bps < 0.0
        || payload.cex_slippage_bps > 1_000.0
    {
        return Err(SeamError::Validation(format!(
            "cex_slippage_bps out of bounds: {}",
            payload.cex_slippage_bps
        )));
    }
    if payload.max_cex_age_ms < 500 || payload.max_cex_age_ms > 300_000 {
        return Err(SeamError::Validation(format!(
            "max_cex_age_ms out of bounds [500, 300000]: {}",
            payload.max_cex_age_ms
        )));
    }
    if payload.expires_at_utc <= payload.issued_at_utc {
        return Err(SeamError::Validation(
            "expires_at_utc must be strictly after issued_at_utc".into(),
        ));
    }
    Ok(())
}

/// Compiles and offline-signs a `monday.ontology_compiled_bundle.v3_1` JSON file into a
/// `monday.mev_shadow_bundle.v1` JSON artifact for `monday-mev-searcher`.
pub fn compile_v3_mev_shadow_bundle(
    req: &CompileV3MevBundleRequest,
) -> Result<CompileV3MevBundleOutput, SeamError> {
    if req.key_id.trim().is_empty() {
        return Err(SeamError::Validation("key_id cannot be empty".into()));
    }
    if req.ttl_seconds <= 0 || req.ttl_seconds > 365 * 86_400 {
        return Err(SeamError::Validation(format!(
            "ttl_seconds out of bounds (1..=31536000): {}",
            req.ttl_seconds
        )));
    }
    let bytes = read_bound_regular(&req.input_path, MAX_BUNDLE_BYTES)?;
    let compiled: OntologyCompiledBundle = serde_json::from_slice(&bytes)?;

    if compiled.schema_version != ONTOLOGY_COMPILED_BUNDLE_SCHEMA {
        return Err(SeamError::Validation(format!(
            "expected schemaVersion '{ONTOLOGY_COMPILED_BUNDLE_SCHEMA}', got '{}'",
            compiled.schema_version
        )));
    }
    if !compiled.compatible || !compiled.compatibility_issues.is_empty() {
        return Err(SeamError::Validation(format!(
            "refusing to sign incompatible Ontology bundle: {:?}",
            compiled.compatibility_issues
        )));
    }
    if compiled.rust_execution_archetype != "AtomicOnchain" {
        return Err(SeamError::Validation(format!(
            "mev shadow bundle requires rustExecutionArchetype='AtomicOnchain', got '{}'",
            compiled.rust_execution_archetype
        )));
    }
    if compiled.environment != "shadow" {
        return Err(SeamError::Validation(format!(
            "refusing non-shadow environment '{}' for read-only MEV searcher bundle",
            compiled.environment
        )));
    }
    if compiled.hard_risk_envelope.allow_live_execution {
        return Err(SeamError::Validation(
            "refusing bundle with hardRiskEnvelope.allowLiveExecution=true for shadow-only searcher"
                .into(),
        ));
    }

    let defaults = compiled.mev_searcher_params.as_ref();
    if let Some(d) = defaults {
        if !d.research_only || d.executable {
            return Err(SeamError::Validation(
                "mevSearcherParams must keep researchOnly=true and executable=false".into(),
            ));
        }
    }

    let principal_usd = req
        .principal_usd
        .or_else(|| defaults.map(|d| d.principal_usd))
        .unwrap_or(2_000.0);
    if let Some(max_notional) = compiled.hard_risk_envelope.max_order_notional_usd {
        if max_notional.is_finite() && principal_usd > max_notional {
            return Err(SeamError::Validation(format!(
                "principal_usd ({principal_usd}) exceeds hardRiskEnvelope.maxOrderNotionalUsd ({max_notional})"
            )));
        }
    }
    let min_net_bps = req
        .min_net_bps
        .or_else(|| defaults.map(|d| d.min_net_bps))
        .unwrap_or(1.0);
    let cex_fee_bps = req
        .cex_fee_bps
        .or_else(|| defaults.map(|d| d.cex_fee_bps))
        .unwrap_or(7.5);
    let cex_slippage_bps = req
        .cex_slippage_bps
        .or_else(|| defaults.map(|d| d.cex_slippage_bps))
        .unwrap_or(1.0);
    if let Some(max_slip) = compiled.hard_risk_envelope.max_slippage_bps {
        if max_slip.is_finite() && cex_slippage_bps > max_slip {
            return Err(SeamError::Validation(format!(
                "cex_slippage_bps ({cex_slippage_bps}) exceeds hardRiskEnvelope.maxSlippageBps ({max_slip})"
            )));
        }
    }
    let max_cex_age_ms = req
        .max_cex_age_ms
        .or_else(|| defaults.map(|d| d.max_cex_age_ms))
        .unwrap_or(5_000);

    let program_id = compiled
        .program_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("prog:{}", compiled.mandate_id));
    let chain_id = if req.chain_id == 0 {
        BSC_CHAIN_ID
    } else {
        req.chain_id
    };

    let issued_at_utc = req.now;
    let expires_at_utc = req.now + Duration::seconds(req.ttl_seconds);
    let payload = MevShadowBundlePayload {
        mandate_id: compiled.mandate_id,
        program_id,
        config_digest: compiled.config_digest,
        chain_id,
        environment: "shadow".to_string(),
        principal_usd,
        min_net_bps,
        cex_fee_bps,
        cex_slippage_bps,
        max_cex_age_ms,
        verify_crossed_ticks: req.verify_crossed_ticks,
        research_only: true,
        executable: false,
        issued_at_utc,
        expires_at_utc,
    };
    validate_payload(&payload)?;

    let bundle_digest = compute_mev_shadow_bundle_digest(&payload)?;
    let signing_message = format!("{MEV_SHADOW_BUNDLE_SCHEMA}:{bundle_digest}");
    let signing_key = load_signing_key(&req.signing_key_path)?;
    let verifying_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let signature = signing_key.sign(signing_message.as_bytes());
    let signed = SignedMevShadowBundle {
        schema_version: MEV_SHADOW_BUNDLE_SCHEMA.to_string(),
        payload: payload.clone(),
        bundle_digest: bundle_digest.clone(),
        key_id: req.key_id.clone(),
        signature_hex: hex::encode(signature.to_bytes()),
    };

    let write_policy = WritePolicy::default()
        .with_mode(0o644)
        .with_create_parent(true)
        .with_sync_parent(true);
    write_json_atomic(&req.output_path, &signed, write_policy)?;

    Ok(CompileV3MevBundleOutput {
        schema_version: signed.schema_version,
        mandate_id: payload.mandate_id,
        program_id: payload.program_id,
        config_digest: payload.config_digest,
        bundle_digest,
        key_id: signed.key_id,
        verifying_key_hex,
        issued_at_utc,
        expires_at_utc,
        output_path: req.output_path.clone(),
    })
}

/// Offline fail-closed verifier for `monday.mev_shadow_bundle.v1`.
pub fn verify_v3_mev_shadow_bundle(
    bundle_path: &Path,
    trusted_keys_path: &Path,
    now: DateTime<Utc>,
) -> Result<VerifyV3MevBundleOutput, SeamError> {
    let bytes = read_bound_regular(bundle_path, MAX_BUNDLE_BYTES)?;
    let signed: SignedMevShadowBundle = serde_json::from_slice(&bytes)?;
    if signed.schema_version != MEV_SHADOW_BUNDLE_SCHEMA {
        return Err(SeamError::Validation(format!(
            "unexpected schema_version '{}'",
            signed.schema_version
        )));
    }
    validate_payload(&signed.payload)?;
    let expected_digest = compute_mev_shadow_bundle_digest(&signed.payload)?;
    if signed.bundle_digest != expected_digest {
        return Err(SeamError::Validation(
            "bundle_digest mismatch (payload tampered)".into(),
        ));
    }
    if now < signed.payload.issued_at_utc {
        return Err(SeamError::Validation(
            "mev shadow bundle is not yet valid (issued_at_utc in future)".into(),
        ));
    }
    if now >= signed.payload.expires_at_utc {
        return Err(SeamError::Validation("mev shadow bundle has expired".into()));
    }
    let trusted = load_trusted_verifying_keys(trusted_keys_path)?;
    let key = trusted
        .get(&signed.key_id)
        .ok_or(GovernanceError::UnknownSigningKey)?;
    let sig_bytes = hex::decode(&signed.signature_hex)
        .map_err(|_| GovernanceError::InvalidSignatureEncoding)?;
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| GovernanceError::InvalidSignatureEncoding)?;
    let signing_message = format!("{MEV_SHADOW_BUNDLE_SCHEMA}:{}", signed.bundle_digest);
    key.verify_strict(signing_message.as_bytes(), &sig)
        .map_err(|_| GovernanceError::InvalidSignature)?;

    Ok(VerifyV3MevBundleOutput {
        verified: true,
        schema_version: signed.schema_version,
        mandate_id: signed.payload.mandate_id,
        program_id: signed.payload.program_id,
        config_digest: signed.payload.config_digest,
        bundle_digest: signed.bundle_digest,
        key_id: signed.key_id,
        chain_id: signed.payload.chain_id,
        expires_at_utc: signed.payload.expires_at_utc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle_sign::generate_keypair;
    use tempfile::tempdir;

    fn sample_compiled_json(compatible: bool, allow_live: bool) -> String {
        serde_json::json!({
            "schemaVersion": ONTOLOGY_COMPILED_BUNDLE_SCHEMA,
            "mandateId": "src:mandate:bsc-clmm-mev-shadow-tyo",
            "programId": "src:prog:bsc-clmm-mev-shadow",
            "environment": "shadow",
            "rustExecutionArchetype": "AtomicOnchain",
            "compatible": compatible,
            "compatibilityIssues": if compatible { serde_json::json!([]) } else { serde_json::json!(["transfer_corridor_paused:c1"]) },
            "configDigest": "a".repeat(64),
            "hardRiskEnvelope": {
                "allowLiveExecution": allow_live,
                "maxOrderNotionalUsd": 2500.0,
                "maxSlippageBps": 15.0
            },
            "mevSearcherParams": {
                "principalUsd": 2000.0,
                "minNetBps": 1.0,
                "cexFeeBps": 7.5,
                "cexSlippageBps": 1.0,
                "maxCexAgeMs": 5000,
                "researchOnly": true,
                "executable": false
            }
        })
        .to_string()
    }

    #[test]
    fn compile_sign_and_verify_roundtrip_and_fail_closed_guards() {
        let dir = tempdir().expect("tempdir");
        let priv_key = dir.path().join("signer.key");
        let pub_keys = dir.path().join("trusted-keys.json");
        generate_keypair("mev-key-1", &priv_key, Some(&pub_keys)).expect("keygen");

        let input = dir.path().join("compiled.json");
        std::fs::write(&input, sample_compiled_json(true, false)).expect("write input");
        let out_bundle = dir.path().join("bundle.json");
        let now = DateTime::parse_from_rfc3339("2026-12-17T08:00:00Z")
            .expect("now")
            .with_timezone(&Utc);

        let compiled = compile_v3_mev_shadow_bundle(&CompileV3MevBundleRequest {
            input_path: input.clone(),
            signing_key_path: priv_key.clone(),
            key_id: "mev-key-1".to_string(),
            output_path: out_bundle.clone(),
            chain_id: 56,
            ttl_seconds: 86_400,
            principal_usd: None,
            min_net_bps: None,
            cex_fee_bps: None,
            cex_slippage_bps: None,
            max_cex_age_ms: None,
            verify_crossed_ticks: true,
            now,
        })
        .expect("compile & sign");
        assert_eq!(compiled.mandate_id, "src:mandate:bsc-clmm-mev-shadow-tyo");
        assert_eq!(compiled.bundle_digest.len(), 64);

        let verified =
            verify_v3_mev_shadow_bundle(&out_bundle, &pub_keys, now + Duration::seconds(60))
                .expect("verify");
        assert!(verified.verified);
        assert_eq!(verified.bundle_digest, compiled.bundle_digest);

        // Expired fails closed
        assert!(
            verify_v3_mev_shadow_bundle(&out_bundle, &pub_keys, now + Duration::seconds(86_401))
                .is_err()
        );

        // Tampered payload fails closed
        let tampered = std::fs::read_to_string(&out_bundle)
            .expect("read")
            .replace("2000.0", "2100.0");
        let tampered_path = dir.path().join("tampered.json");
        std::fs::write(&tampered_path, tampered).expect("write tampered");
        assert!(
            verify_v3_mev_shadow_bundle(&tampered_path, &pub_keys, now + Duration::seconds(60))
                .is_err()
        );

        // Incompatible Ontology bundle fails closed
        let bad_compat = dir.path().join("incompat.json");
        std::fs::write(&bad_compat, sample_compiled_json(false, false)).expect("write");
        assert!(compile_v3_mev_shadow_bundle(&CompileV3MevBundleRequest {
            input_path: bad_compat,
            signing_key_path: priv_key.clone(),
            key_id: "mev-key-1".to_string(),
            output_path: dir.path().join("bad1.json"),
            chain_id: 56,
            ttl_seconds: 86_400,
            principal_usd: None,
            min_net_bps: None,
            cex_fee_bps: None,
            cex_slippage_bps: None,
            max_cex_age_ms: None,
            verify_crossed_ticks: true,
            now,
        })
        .is_err());

        // allowLiveExecution=true fails closed
        let bad_live = dir.path().join("live.json");
        std::fs::write(&bad_live, sample_compiled_json(true, true)).expect("write");
        assert!(compile_v3_mev_shadow_bundle(&CompileV3MevBundleRequest {
            input_path: bad_live,
            signing_key_path: priv_key.clone(),
            key_id: "mev-key-1".to_string(),
            output_path: dir.path().join("bad2.json"),
            chain_id: 56,
            ttl_seconds: 86_400,
            principal_usd: None,
            min_net_bps: None,
            cex_fee_bps: None,
            cex_slippage_bps: None,
            max_cex_age_ms: None,
            verify_crossed_ticks: true,
            now,
        })
        .is_err());

        // Override exceeding maxOrderNotionalUsd fails closed
        assert!(compile_v3_mev_shadow_bundle(&CompileV3MevBundleRequest {
            input_path: input,
            signing_key_path: priv_key,
            key_id: "mev-key-1".to_string(),
            output_path: dir.path().join("bad3.json"),
            chain_id: 56,
            ttl_seconds: 86_400,
            principal_usd: Some(9_999.0),
            min_net_bps: None,
            cex_fee_bps: None,
            cex_slippage_bps: None,
            max_cex_age_ms: None,
            verify_crossed_ticks: true,
            now,
        })
        .is_err());
    }
}
