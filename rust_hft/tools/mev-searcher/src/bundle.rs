//! Offline Ed25519 verification for signed MondayV3 shadow searcher bundles
//! (`monday.mev_shadow_bundle.v1`).
//!
//! Strictly local & fail-closed: zero network/Foundry calls, zero private keys, and enforces
//! `research_only = true`, `executable = false`, exact chain_id match, canonical SHA-256 digest
//! integrity, strict Ed25519 signature verification, and validity window checks.

#![forbid(unsafe_code)]

use crate::config::SearchParams;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use thiserror::Error;

const MAX_BUNDLE_FILE_BYTES: u64 = 1024 * 1024;
pub const MEV_SHADOW_BUNDLE_SCHEMA: &str = "monday.mev_shadow_bundle.v1";

#[derive(Debug, Error)]
pub enum BundleVerifyError {
    #[error("I/O error reading bundle or keys: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("bundle validation failed: {0}")]
    Validation(String),
    #[error("unknown signing key_id: {0}")]
    UnknownKey(String),
    #[error("invalid Ed25519 key or signature encoding")]
    InvalidCryptoEncoding,
    #[error("Ed25519 signature verification failed")]
    InvalidSignature,
}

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedMevShadowBundle {
    pub schema_version: String,
    pub payload: MevShadowBundlePayload,
    pub bundle_digest: String,
    pub key_id: String,
    pub signature_hex: String,
}

/// Verified bundle receipt metadata surfaced in `status.json` so GCP MondayV3 can project an
/// authoritative `ExecutionReceipt` and verify `TradingMandate.observedDigest == bundle_digest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedBundleMetadata {
    pub schema_version: String,
    pub mandate_id: String,
    pub program_id: String,
    pub bundle_digest: String,
    pub config_digest: String,
    pub key_id: String,
    pub issued_at_utc: String,
    pub expires_at_utc: String,
    pub verified_at_ms: u64,
    pub reload_sequence: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reload_error: Option<String>,
}

impl SignedMevShadowBundle {
    pub fn apply_to_search_params(&self, base: &SearchParams) -> SearchParams {
        SearchParams {
            chain_id: self.payload.chain_id,
            principal_usd: self.payload.principal_usd,
            min_net_bps: self.payload.min_net_bps,
            cex_fee_bps: self.payload.cex_fee_bps,
            cex_slippage_bps: self.payload.cex_slippage_bps,
            max_cex_age_ms: self.payload.max_cex_age_ms,
            verify_crossed_ticks: self.payload.verify_crossed_ticks,
            ..base.clone()
        }
    }

    pub fn to_verified_metadata(
        &self,
        verified_at_ms: u64,
        reload_sequence: u64,
    ) -> VerifiedBundleMetadata {
        VerifiedBundleMetadata {
            schema_version: self.schema_version.clone(),
            mandate_id: self.payload.mandate_id.clone(),
            program_id: self.payload.program_id.clone(),
            bundle_digest: self.bundle_digest.clone(),
            config_digest: self.payload.config_digest.clone(),
            key_id: self.key_id.clone(),
            issued_at_utc: self.payload.issued_at_utc.to_rfc3339(),
            expires_at_utc: self.payload.expires_at_utc.to_rfc3339(),
            verified_at_ms,
            reload_sequence,
            last_reload_error: None,
        }
    }
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, BundleVerifyError> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(BundleVerifyError::Validation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_BUNDLE_FILE_BYTES {
        return Err(BundleVerifyError::Validation(format!(
            "{} exceeds max size {} bytes",
            path.display(),
            MAX_BUNDLE_FILE_BYTES
        )));
    }
    Ok(fs::read(path)?)
}

fn load_trusted_keys(path: &Path) -> Result<BTreeMap<String, VerifyingKey>, BundleVerifyError> {
    let bytes = read_bounded(path)?;
    let raw: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
    let mut keys = BTreeMap::new();
    for (key_id, hex_pub) in raw {
        let decoded =
            hex::decode(hex_pub.trim()).map_err(|_| BundleVerifyError::InvalidCryptoEncoding)?;
        let arr: [u8; 32] = decoded
            .try_into()
            .map_err(|_| BundleVerifyError::InvalidCryptoEncoding)?;
        let vk =
            VerifyingKey::from_bytes(&arr).map_err(|_| BundleVerifyError::InvalidCryptoEncoding)?;
        keys.insert(key_id, vk);
    }
    if keys.is_empty() {
        return Err(BundleVerifyError::Validation(
            "trusted keys map cannot be empty".into(),
        ));
    }
    Ok(keys)
}

pub fn compute_payload_digest(
    payload: &MevShadowBundlePayload,
) -> Result<String, BundleVerifyError> {
    let bytes = serde_json::to_vec(payload)?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(hex::encode(hasher.finalize()))
}

pub fn load_and_verify_shadow_bundle(
    bundle_path: &Path,
    trusted_keys_path: &Path,
    expected_chain_id: u64,
    now: DateTime<Utc>,
) -> Result<SignedMevShadowBundle, BundleVerifyError> {
    let bytes = read_bounded(bundle_path)?;
    let signed: SignedMevShadowBundle = serde_json::from_slice(&bytes)?;
    if signed.schema_version != MEV_SHADOW_BUNDLE_SCHEMA {
        return Err(BundleVerifyError::Validation(format!(
            "unexpected schema_version '{}'",
            signed.schema_version
        )));
    }
    let p = &signed.payload;
    if p.mandate_id.trim().is_empty() || p.program_id.trim().is_empty() {
        return Err(BundleVerifyError::Validation(
            "mandate_id and program_id must be non-empty".into(),
        ));
    }
    if p.config_digest.len() != 64
        || !p
            .config_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(BundleVerifyError::Validation(
            "config_digest must be a 64-char lowercase hex SHA-256".into(),
        ));
    }
    if p.chain_id != expected_chain_id {
        return Err(BundleVerifyError::Validation(format!(
            "chain_id mismatch: bundle={} expected={expected_chain_id}",
            p.chain_id
        )));
    }
    if p.environment != "shadow" || !p.research_only || p.executable {
        return Err(BundleVerifyError::Validation(
            "bundle violates shadow-only invariant (environment='shadow', research_only=true, executable=false)"
                .into(),
        ));
    }
    if !p.principal_usd.is_finite() || p.principal_usd <= 0.0 || p.principal_usd > 1_000_000.0 {
        return Err(BundleVerifyError::Validation(format!(
            "principal_usd out of bounds: {}",
            p.principal_usd
        )));
    }
    if !p.min_net_bps.is_finite() || p.min_net_bps < 0.0 || p.min_net_bps > 10_000.0 {
        return Err(BundleVerifyError::Validation(format!(
            "min_net_bps out of bounds: {}",
            p.min_net_bps
        )));
    }
    if !p.cex_fee_bps.is_finite() || p.cex_fee_bps < 0.0 || p.cex_fee_bps > 1_000.0 {
        return Err(BundleVerifyError::Validation(format!(
            "cex_fee_bps out of bounds: {}",
            p.cex_fee_bps
        )));
    }
    if !p.cex_slippage_bps.is_finite() || p.cex_slippage_bps < 0.0 || p.cex_slippage_bps > 1_000.0
    {
        return Err(BundleVerifyError::Validation(format!(
            "cex_slippage_bps out of bounds: {}",
            p.cex_slippage_bps
        )));
    }
    if p.max_cex_age_ms < 500 || p.max_cex_age_ms > 300_000 {
        return Err(BundleVerifyError::Validation(format!(
            "max_cex_age_ms out of bounds: {}",
            p.max_cex_age_ms
        )));
    }
    if now < p.issued_at_utc {
        return Err(BundleVerifyError::Validation(
            "bundle issued_at_utc is in the future".into(),
        ));
    }
    if now >= p.expires_at_utc {
        return Err(BundleVerifyError::Validation("bundle has expired".into()));
    }

    let expected_digest = compute_payload_digest(p)?;
    if signed.bundle_digest != expected_digest {
        return Err(BundleVerifyError::Validation(
            "bundle_digest mismatch (payload tampered)".into(),
        ));
    }

    let keys = load_trusted_keys(trusted_keys_path)?;
    let vk = keys
        .get(&signed.key_id)
        .ok_or_else(|| BundleVerifyError::UnknownKey(signed.key_id.clone()))?;
    let sig_bytes = hex::decode(&signed.signature_hex)
        .map_err(|_| BundleVerifyError::InvalidCryptoEncoding)?;
    let sig =
        Signature::from_slice(&sig_bytes).map_err(|_| BundleVerifyError::InvalidCryptoEncoding)?;
    let msg = format!("{MEV_SHADOW_BUNDLE_SCHEMA}:{}", signed.bundle_digest);
    vk.verify_strict(msg.as_bytes(), &sig)
        .map_err(|_| BundleVerifyError::InvalidSignature)?;

    Ok(signed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use ed25519_dalek::{Signer, SigningKey};
    use tempfile::tempdir;

    fn make_signed(
        signing_key: &SigningKey,
        key_id: &str,
        payload: MevShadowBundlePayload,
    ) -> SignedMevShadowBundle {
        let digest = compute_payload_digest(&payload).expect("digest");
        let msg = format!("{MEV_SHADOW_BUNDLE_SCHEMA}:{digest}");
        let sig = signing_key.sign(msg.as_bytes());
        SignedMevShadowBundle {
            schema_version: MEV_SHADOW_BUNDLE_SCHEMA.to_string(),
            payload,
            bundle_digest: digest,
            key_id: key_id.to_string(),
            signature_hex: hex::encode(sig.to_bytes()),
        }
    }

    fn base_payload(now: DateTime<Utc>) -> MevShadowBundlePayload {
        MevShadowBundlePayload {
            mandate_id: "src:mandate:bsc-clmm-mev-shadow-tyo".to_string(),
            program_id: "src:prog:bsc-clmm-mev-shadow".to_string(),
            config_digest: "b".repeat(64),
            chain_id: 56,
            environment: "shadow".to_string(),
            principal_usd: 1_500.0,
            min_net_bps: 2.5,
            cex_fee_bps: 8.0,
            cex_slippage_bps: 1.5,
            max_cex_age_ms: 6_000,
            verify_crossed_ticks: true,
            research_only: true,
            executable: false,
            issued_at_utc: now - Duration::seconds(60),
            expires_at_utc: now + Duration::seconds(3600),
        }
    }

    #[test]
    fn verifies_valid_bundle_and_rejects_tamper_expiry_wrong_chain_and_executable() {
        let dir = tempdir().expect("tempdir");
        let sk = SigningKey::from_bytes(&[7_u8; 32]);
        let mut key_map = BTreeMap::new();
        key_map.insert(
            "key-v1".to_string(),
            hex::encode(sk.verifying_key().to_bytes()),
        );
        let keys_path = dir.path().join("trusted-keys.json");
        fs::write(&keys_path, serde_json::to_vec(&key_map).expect("json")).expect("write keys");

        let now = DateTime::parse_from_rfc3339("2026-12-17T08:00:00Z")
            .expect("now")
            .with_timezone(&Utc);
        let bundle = make_signed(&sk, "key-v1", base_payload(now));
        let bundle_path = dir.path().join("bundle.json");
        fs::write(&bundle_path, serde_json::to_vec(&bundle).expect("json")).expect("write");

        let verified = load_and_verify_shadow_bundle(&bundle_path, &keys_path, 56, now)
            .expect("valid bundle passes");
        let applied = verified.apply_to_search_params(&SearchParams::default());
        assert_eq!(applied.principal_usd, 1_500.0);
        assert_eq!(applied.min_net_bps, 2.5);
        assert_eq!(applied.cex_fee_bps, 8.0);
        assert_eq!(applied.max_cex_age_ms, 6_000);

        // Wrong chain fails closed
        assert!(load_and_verify_shadow_bundle(&bundle_path, &keys_path, 1, now).is_err());

        // Expired fails closed
        assert!(load_and_verify_shadow_bundle(
            &bundle_path,
            &keys_path,
            56,
            now + Duration::seconds(4000)
        )
        .is_err());

        // executable=true even with valid signature fails closed
        let mut bad_exec = base_payload(now);
        bad_exec.executable = true;
        let exec_bundle = make_signed(&sk, "key-v1", bad_exec);
        let exec_path = dir.path().join("exec.json");
        fs::write(&exec_path, serde_json::to_vec(&exec_bundle).expect("json")).expect("write");
        assert!(load_and_verify_shadow_bundle(&exec_path, &keys_path, 56, now).is_err());

        // Tampered principal_usd without re-signing fails closed
        let tampered_json = serde_json::to_string(&bundle)
            .expect("json")
            .replace("1500.0", "1600.0");
        let tampered_path = dir.path().join("tampered.json");
        fs::write(&tampered_path, tampered_json).expect("write");
        assert!(load_and_verify_shadow_bundle(&tampered_path, &keys_path, 56, now).is_err());
    }
}
