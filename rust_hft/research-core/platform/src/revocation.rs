//! Signed source revocation witnesses never create admission or refund budget.
use anyhow::{ensure, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use {
    crate::identity, crate::valid_digest,
    hft_research_worker_contracts::admission::NativeAdmissionTrust,
};

pub const NATIVE_REQUEST_REVOCATION_SCHEMA: &str = "monday.native_request_revocation.v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeRequestRevocation {
    pub schema: String,
    pub tenant: String,
    pub request_sha256: String,
    pub operation_sha256: String,
    pub family_id: String,
    pub root_grant_sha256: String,
    pub reason_receipt_sha256: String,
    pub effective_ms: i64,
    pub issued_ms: i64,
}
impl NativeRequestRevocation {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == NATIVE_REQUEST_REVOCATION_SCHEMA
                && !self.tenant.is_empty()
                && self.tenant.len() <= 128
                && self.tenant.trim() == self.tenant
                && !self.family_id.is_empty()
                && self.family_id.len() <= 128
                && self.family_id.trim() == self.family_id
                && self.effective_ms > 0
                && self.issued_ms > 0,
            "invalid native revocation scope or time"
        );
        ensure!(
            [
                &self.request_sha256,
                &self.operation_sha256,
                &self.root_grant_sha256,
                &self.reason_receipt_sha256,
            ]
            .into_iter()
            .all(|value| valid_digest(value)),
            "incomplete native revocation identities"
        );
        // Source revoked_at can be scheduled after the host export timestamp.
        Ok(())
    }
    pub fn id(&self) -> Result<String> {
        self.validate()?;
        identity(self)
    }
    pub fn matches_admission(
        &self,
        admission: &hft_research_worker_contracts::admission::NativeAdmission,
    ) -> Result<()> {
        self.validate()?;
        admission.validate()?;
        ensure!(
            self.tenant == admission.tenant
                && self.request_sha256 == admission.admission.request_sha256
                && self.operation_sha256 == admission.operation_sha256
                && self.family_id == admission.family_id
                && self.root_grant_sha256 == admission.root_grant_sha256,
            "revocation changed the admitted native request"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SignedNativeRequestRevocation {
    pub evidence: NativeRequestRevocation,
    pub key_id: String,
    pub evidence_sha256: String,
    pub signature_hex: String,
}
impl SignedNativeRequestRevocation {
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.key_id.is_empty()
                && self.key_id.len() <= 128
                && self.evidence.id()? == self.evidence_sha256,
            "invalid native revocation signer or evidence"
        );
        hft_research_worker_contracts::admission::native_signing_bytes(
            NATIVE_REQUEST_REVOCATION_SCHEMA,
            &self.key_id,
            &self.evidence_sha256,
        )
    }
}

/// Host witness only. The caller must first authenticate, publish and read back
/// the source receipt. A signature cannot replace those source-ledger checks.
pub fn sign_revocation(
    evidence: NativeRequestRevocation,
    key_id: String,
    key: &SigningKey,
) -> Result<SignedNativeRequestRevocation> {
    let evidence_sha256 = evidence.id()?;
    let mut signed = SignedNativeRequestRevocation {
        evidence,
        key_id,
        evidence_sha256,
        signature_hex: String::new(),
    };
    signed.signature_hex = key
        .sign(&signed.signing_bytes()?)
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(signed)
}

pub struct VerifiedNativeRequestRevocation {
    signed: SignedNativeRequestRevocation,
    trust_sha256: String,
}
impl VerifiedNativeRequestRevocation {
    pub fn evidence(&self) -> &NativeRequestRevocation {
        &self.signed.evidence
    }
    pub fn signed(&self) -> &SignedNativeRequestRevocation {
        &self.signed
    }
    pub fn trust_sha256(&self) -> &str {
        &self.trust_sha256
    }
}

pub fn verify_revocation(
    trust: &NativeAdmissionTrust,
    signed: &SignedNativeRequestRevocation,
) -> Result<VerifiedNativeRequestRevocation> {
    ensure!(
        trust.schema == "monday.native_reservation_trust.v1"
            && (1..=32).contains(&trust.native_reservation_keys.len()),
        "native reservation trust required"
    );
    let public = trust
        .native_reservation_keys
        .get(&signed.key_id)
        .context("untrusted native revocation issuer")?;
    let decode = |value: &str, bytes: usize| -> Result<Vec<u8>> {
        ensure!(
            value.len() == bytes * 2
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid native revocation signature encoding"
        );
        (0..value.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&value[index..index + 2], 16).map_err(Into::into))
            .collect()
    };
    let public: [u8; 32] = decode(public, 32)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid native public key"))?;
    let signature = Signature::from_slice(&decode(&signed.signature_hex, 64)?)?;
    VerifyingKey::from_bytes(&public)?.verify_strict(&signed.signing_bytes()?, &signature)?;
    Ok(VerifiedNativeRequestRevocation {
        signed: signed.clone(),
        trust_sha256: identity(trust)?,
    })
}
