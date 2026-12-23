//! Stateless offline Ed25519 signer and verifier for `monday.runtime_bundle.v1`
//! and `SignedDeploymentEnvelope`, matching `hft-governance-contracts` and `hft-live`
//! byte-for-byte without depending on `alpha-harness`.

use crate::exporter::load_trusted_verifying_keys;
use crate::SeamError;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hft_fs_safety::{read_bound_regular, write_atomic_replace, write_json_atomic, WritePolicy};
use hft_governance_contracts::runtime_bundle::{RuntimeArtifact, RuntimeBundle};
use hft_governance_contracts::{
    deployment_scope_hash, sign_envelope, verify_envelope, AllowedIntentType, ApprovalClass,
    DeploymentEnvelope, GovernanceError, RuntimeApprovalEvidence, RuntimeEnvelopePolicy,
    SignedDeploymentEnvelope, VerifiedDeploymentEnvelope,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_CONTRACT_BYTES: u64 = 16 * 1024 * 1024;

/// Output metadata from `keygen` (never includes the private key bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeygenOutput {
    pub key_id: String,
    pub verifying_key_hex: String,
    pub private_key_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key_path: Option<PathBuf>,
}

/// Optional detached Ed25519 attestation over a finalized `monday.runtime_bundle.v1` hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeBundleAttestation {
    pub schema_version: String,
    pub bundle_id: String,
    pub bundle_hash: String,
    pub key_id: String,
    pub signature_hex: String,
}

/// Summary returned by `sign-bundle`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignBundleOutput {
    pub schema_version: String,
    pub bundle_id: String,
    pub bundle_hash: String,
    pub output_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestation_path: Option<PathBuf>,
}

/// Summary returned by `sign-envelope`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignEnvelopeOutput {
    pub deployment_id: String,
    pub payload_hash: String,
    pub scope_hash: String,
    pub key_id: String,
    pub verifying_key_hex: String,
    pub output_path: PathBuf,
}

/// Policy file accepted by `verify-envelope`: either a full `RuntimeEnvelopePolicy`
/// or `hft-live`'s `RuntimePolicyDocument` plus CLI-supplied config/risk hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyFileDocument {
    pub account_id: String,
    pub venue: String,
    pub allowed_instruments: Vec<String>,
    pub allowed_intent_types: Vec<hft_governance_contracts::AllowedIntentType>,
    #[serde(default)]
    pub runtime_config_hash: Option<String>,
    #[serde(default)]
    pub risk_policy_hash: Option<String>,
    pub max_notional: f64,
    pub max_symbol_exposure: f64,
    pub max_order_size: f64,
    pub max_slippage_bps: f64,
    #[serde(default)]
    pub approvals: Vec<RuntimeApprovalEvidence>,
    #[serde(default)]
    pub runtime_paused: bool,
}

/// Result returned by `verify-envelope`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyEnvelopeOutput {
    pub verified: bool,
    pub deployment_id: String,
    pub bundle_id: String,
    pub bundle_hash: String,
    pub payload_hash: String,
    pub scope_hash: String,
    pub key_id: String,
    pub policy_checked: bool,
    pub bundle_checked: bool,
}

/// Generates a fresh Ed25519 signing key from OS CSPRNG (`getrandom`) and writes the
/// 64-hex private key atomically with mode `0o600` (and optional trusted-keys JSON map).
pub fn generate_keypair(
    key_id: &str,
    private_key_out: &Path,
    public_key_out: Option<&Path>,
) -> Result<KeygenOutput, SeamError> {
    if key_id.trim().is_empty() {
        return Err(SeamError::Validation("key_id cannot be empty".to_string()));
    }
    let mut seed = [0_u8; 32];
    getrandom::getrandom(&mut seed)
        .map_err(|error| SeamError::Io(format!("OS CSPRNG failed: {error}")))?;
    let signing_key = SigningKey::from_bytes(&seed);
    let verifying_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let private_hex = format!("{}\n", hex::encode(seed));

    let private_policy = WritePolicy::default()
        .with_mode(0o600)
        .with_create_parent(true)
        .with_sync_parent(true);
    write_atomic_replace(private_key_out, private_hex.as_bytes(), private_policy)?;

    if let Some(pub_path) = public_key_out {
        let mut map = BTreeMap::new();
        map.insert(key_id.to_string(), verifying_key_hex.clone());
        let public_policy = WritePolicy::default()
            .with_mode(0o644)
            .with_create_parent(true)
            .with_sync_parent(true);
        write_json_atomic(pub_path, &map, public_policy)?;
    }

    Ok(KeygenOutput {
        key_id: key_id.to_string(),
        verifying_key_hex,
        private_key_path: private_key_out.to_path_buf(),
        public_key_path: public_key_out.map(Path::to_path_buf),
    })
}

/// Loads a 32-byte hex-encoded Ed25519 `SigningKey` using `hft-fs-safety`.
pub fn load_signing_key(path: &Path) -> Result<SigningKey, SeamError> {
    let bytes = read_bound_regular(path, 4096)?;
    let hex_str = std::str::from_utf8(&bytes)
        .map_err(|error| SeamError::Validation(format!("signing key is not UTF-8: {error}")))?;
    let raw = hex::decode(hex_str.trim())
        .map_err(|error| SeamError::Validation(format!("signing key is not valid hex: {error}")))?;
    let arr: [u8; 32] = raw
        .try_into()
        .map_err(|_| SeamError::Validation("signing key must be exactly 32 bytes".to_string()))?;
    Ok(SigningKey::from_bytes(&arr))
}

/// Validates and finalizes a `monday.runtime_bundle.v1` JSON artifact (computing exact
/// canonical `bundle_hash`), writes it atomically, and optionally signs a detached attestation.
pub fn seal_runtime_bundle(
    input_path: &Path,
    output_path: &Path,
    signing_key_path: Option<&Path>,
    key_id: Option<&str>,
    attestation_out: Option<&Path>,
) -> Result<SignBundleOutput, SeamError> {
    let bytes = read_bound_regular(input_path, MAX_CONTRACT_BYTES)?;
    let bundle: RuntimeBundle = serde_json::from_slice(&bytes)?;
    let finalized = bundle.finalize()?;
    finalized.validate()?;

    let write_policy = WritePolicy::default()
        .with_mode(0o644)
        .with_create_parent(true)
        .with_sync_parent(true);
    write_json_atomic(output_path, &finalized, write_policy)?;

    let written_attestation = match (signing_key_path, key_id, attestation_out) {
        (Some(key_path), Some(kid), Some(att_path)) => {
            if kid.trim().is_empty() {
                return Err(SeamError::Validation("key_id cannot be empty".to_string()));
            }
            let signing_key = load_signing_key(key_path)?;
            let sig = signing_key.sign(finalized.bundle_hash.as_bytes());
            let attestation = RuntimeBundleAttestation {
                schema_version: finalized.schema_version.clone(),
                bundle_id: finalized.bundle_id.clone(),
                bundle_hash: finalized.bundle_hash.clone(),
                key_id: kid.to_string(),
                signature_hex: hex::encode(sig.to_bytes()),
            };
            write_json_atomic(att_path, &attestation, write_policy)?;
            Some(att_path.to_path_buf())
        }
        (None, None, None) => None,
        _ => {
            return Err(SeamError::Validation(
                "detached bundle signing requires --signing-key, --key-id, and --attestation-out together"
                    .to_string(),
            ));
        }
    };

    Ok(SignBundleOutput {
        schema_version: finalized.schema_version,
        bundle_id: finalized.bundle_id,
        bundle_hash: finalized.bundle_hash,
        output_path: output_path.to_path_buf(),
        attestation_path: written_attestation,
    })
}

/// Verifies a detached `RuntimeBundleAttestation` against a `RuntimeBundle` and trusted keys.
pub fn verify_bundle_attestation(
    bundle: &RuntimeBundle,
    attestation: &RuntimeBundleAttestation,
    trusted_keys: &BTreeMap<String, VerifyingKey>,
) -> Result<(), SeamError> {
    bundle.validate()?;
    if attestation.schema_version != bundle.schema_version
        || attestation.bundle_id != bundle.bundle_id
        || attestation.bundle_hash != bundle.bundle_hash
    {
        return Err(SeamError::Validation(
            "bundle attestation metadata does not match finalized RuntimeBundle".to_string(),
        ));
    }
    let key = trusted_keys
        .get(&attestation.key_id)
        .ok_or(GovernanceError::UnknownSigningKey)?;
    let sig_bytes = hex::decode(&attestation.signature_hex)
        .map_err(|_| GovernanceError::InvalidSignatureEncoding)?;
    let sig =
        Signature::from_slice(&sig_bytes).map_err(|_| GovernanceError::InvalidSignatureEncoding)?;
    key.verify_strict(bundle.bundle_hash.as_bytes(), &sig)
        .map_err(|_| GovernanceError::InvalidSignature)?;
    Ok(())
}

/// Signs a `DeploymentEnvelope` using `hft_governance_contracts::sign_envelope`, optionally
/// cross-checking binding to a finalized `RuntimeBundle`, and writes `SignedDeploymentEnvelope`
/// atomically via `hft-fs-safety`.
pub fn sign_deployment_envelope_file(
    input_path: &Path,
    signing_key_path: &Path,
    key_id: &str,
    output_path: &Path,
    bundle_path: Option<&Path>,
) -> Result<SignEnvelopeOutput, SeamError> {
    let bytes = read_bound_regular(input_path, MAX_CONTRACT_BYTES)?;
    let envelope: DeploymentEnvelope = serde_json::from_slice(&bytes)?;
    if let Some(b_path) = bundle_path {
        let bundle_bytes = read_bound_regular(b_path, MAX_CONTRACT_BYTES)?;
        let bundle: RuntimeBundle = serde_json::from_slice(&bundle_bytes)?;
        verify_bundle_envelope_binding(&bundle, &envelope)?;
    }
    let signing_key = load_signing_key(signing_key_path)?;
    let verifying_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let scope_hash = deployment_scope_hash(&envelope)?;
    let signed = sign_envelope(envelope, key_id.to_string(), &signing_key)?;

    let write_policy = WritePolicy::default()
        .with_mode(0o644)
        .with_create_parent(true)
        .with_sync_parent(true);
    write_json_atomic(output_path, &signed, write_policy)?;

    Ok(SignEnvelopeOutput {
        deployment_id: signed.envelope.deployment_id,
        payload_hash: signed.envelope.payload_hash,
        scope_hash,
        key_id: signed.key_id,
        verifying_key_hex,
        output_path: output_path.to_path_buf(),
    })
}

/// Parameters for verifying a `SignedDeploymentEnvelope` file.
#[derive(Debug, Clone)]
pub struct VerifyEnvelopeRequest {
    pub envelope_path: PathBuf,
    pub trusted_keys_path: PathBuf,
    pub policy_path: Option<PathBuf>,
    pub runtime_config_hash: Option<String>,
    pub risk_policy_hash: Option<String>,
    pub bundle_path: Option<PathBuf>,
    pub now: DateTime<Utc>,
}

/// Verifies a `SignedDeploymentEnvelope` against trusted keys, validity window, optional
/// `RuntimeEnvelopePolicy` (calling `hft_governance_contracts::verify_envelope`), and optional
/// `RuntimeBundle` binding.
pub fn verify_deployment_envelope_file(
    req: &VerifyEnvelopeRequest,
) -> Result<VerifyEnvelopeOutput, SeamError> {
    let env_bytes = read_bound_regular(&req.envelope_path, MAX_CONTRACT_BYTES)?;
    let signed: SignedDeploymentEnvelope = serde_json::from_slice(&env_bytes)?;
    let trusted_keys = load_trusted_verifying_keys(&req.trusted_keys_path)?;

    let (verified_env, policy_checked): (VerifiedDeploymentEnvelope, bool) = if let Some(
        policy_path,
    ) =
        req.policy_path.as_deref()
    {
        let policy_bytes = read_bound_regular(policy_path, MAX_CONTRACT_BYTES)?;
        let doc: PolicyFileDocument = serde_json::from_slice(&policy_bytes)?;
        if doc.runtime_paused {
            return Err(SeamError::Validation(
                "runtime policy indicates runtime_paused=true".to_string(),
            ));
        }
        let runtime_config_hash = req
                .runtime_config_hash
                .clone()
                .or(doc.runtime_config_hash)
                .ok_or_else(|| {
                    SeamError::Validation(
                        "policy verification requires runtime_config_hash in policy file or --runtime-config-hash"
                            .to_string(),
                    )
                })?;
        let risk_policy_hash = req
                .risk_policy_hash
                .clone()
                .or(doc.risk_policy_hash)
                .ok_or_else(|| {
                    SeamError::Validation(
                        "policy verification requires risk_policy_hash in policy file or --risk-policy-hash"
                            .to_string(),
                    )
                })?;
        let policy = RuntimeEnvelopePolicy {
            account_id: doc.account_id,
            venue: doc.venue,
            allowed_instruments: doc.allowed_instruments,
            allowed_intent_types: doc.allowed_intent_types,
            runtime_config_hash,
            risk_policy_hash,
            max_notional: doc.max_notional,
            max_symbol_exposure: doc.max_symbol_exposure,
            max_order_size: doc.max_order_size,
            max_slippage_bps: doc.max_slippage_bps,
            approvals: doc.approvals,
        };
        let verified = verify_envelope(&signed, &trusted_keys, &policy, req.now, |_| false)?;
        (verified, true)
    } else {
        let verified = verify_envelope_signature_only(&signed, &trusted_keys, req.now)?;
        (verified, false)
    };

    let bundle_checked = if let Some(b_path) = req.bundle_path.as_deref() {
        let bundle_bytes = read_bound_regular(b_path, MAX_CONTRACT_BYTES)?;
        let bundle: RuntimeBundle = serde_json::from_slice(&bundle_bytes)?;
        verify_bundle_envelope_binding(&bundle, &verified_env.0)?;
        true
    } else {
        false
    };

    let scope_hash = deployment_scope_hash(&verified_env.0)?;
    Ok(VerifyEnvelopeOutput {
        verified: true,
        deployment_id: verified_env.0.deployment_id,
        bundle_id: verified_env.0.bundle_id,
        bundle_hash: verified_env.0.bundle_hash,
        payload_hash: verified_env.0.payload_hash,
        scope_hash,
        key_id: signed.key_id,
        policy_checked,
        bundle_checked,
    })
}

pub(crate) fn verify_bundle_envelope_binding(
    bundle: &RuntimeBundle,
    envelope: &DeploymentEnvelope,
) -> Result<(), SeamError> {
    bundle.validate()?;
    if bundle.bundle_id != envelope.bundle_id
        || bundle.bundle_hash != envelope.bundle_hash
        || bundle.candidate_id != envelope.asset_revision_id
    {
        return Err(SeamError::Validation(
            "strategy bundle does not match deployment envelope (bundle_id, bundle_hash, or asset_revision_id)"
                .to_string(),
        ));
    }
    if let RuntimeArtifact::XsPolicy { strategy } = &bundle.artifact {
        if matches!(
            envelope.approval_class,
            ApprovalClass::HumanApprovedLiveSmall | ApprovalClass::SameClassAutoLiveSmall
        ) || envelope
            .allowed_intent_types
            .contains(&AllowedIntentType::StartLiveSmall)
        {
            return Err(SeamError::Validation(
                "XsPolicy runtime bundle cannot bind to LiveSmall approval_class or StartLiveSmall intent"
                    .to_string(),
            ));
        }
        if !envelope
            .allowed_intent_types
            .contains(&AllowedIntentType::LoadAllocatorPolicy)
            || envelope
                .allowed_intent_types
                .contains(&AllowedIntentType::LoadFactor)
            || envelope
                .allowed_intent_types
                .contains(&AllowedIntentType::LoadModel)
            || envelope
                .allowed_intent_types
                .contains(&AllowedIntentType::LoadProbabilityReversal)
        {
            return Err(SeamError::Validation(
                "XsPolicy deployment envelope requires LoadAllocatorPolicy and forbids other artifact load intents"
                    .to_string(),
            ));
        }
        if !envelope.venue.eq_ignore_ascii_case(&strategy.venue) {
            return Err(SeamError::Validation(format!(
                "XsPolicy venue '{}' does not match deployment envelope venue '{}'",
                strategy.venue, envelope.venue
            )));
        }
        if envelope.instruments != strategy.symbols {
            return Err(SeamError::Validation(
                "XsPolicy symbols must match deployment envelope instruments in exact order"
                    .to_string(),
            ));
        }
        let max_gross_notional =
            strategy.starting_balance_usd * strategy.policy.optimizer.max_gross_leverage;
        let max_sym_notional =
            strategy.starting_balance_usd * strategy.policy.optimizer.max_symbol_weight;
        if envelope.max_notional > max_gross_notional + 1e-9
            || envelope.max_symbol_exposure > max_sym_notional + 1e-9
        {
            return Err(SeamError::Validation(
                "XsPolicy deployment envelope notional/symbol limits cannot exceed strategy starting_balance_usd * optimizer leverage/weight caps"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// Cryptographic + schema + validity-window verification when no `RuntimeEnvelopePolicy` is passed.
fn verify_envelope_signature_only(
    signed: &SignedDeploymentEnvelope,
    trusted_keys: &BTreeMap<String, VerifyingKey>,
    now: DateTime<Utc>,
) -> Result<VerifiedDeploymentEnvelope, GovernanceError> {
    signed.envelope.validate()?;
    if signed.key_id.trim().is_empty() {
        return Err(GovernanceError::EmptyField("key_id"));
    }
    let key = trusted_keys
        .get(&signed.key_id)
        .ok_or(GovernanceError::UnknownSigningKey)?;
    let sig_bytes = hex::decode(&signed.signature_hex)
        .map_err(|_| GovernanceError::InvalidSignatureEncoding)?;
    let signature =
        Signature::from_slice(&sig_bytes).map_err(|_| GovernanceError::InvalidSignatureEncoding)?;

    // Recompute payload hash by building a synthetic policy that matches envelope fields so
    // `hft_governance_contracts::verify_envelope` remains the single source of truth for
    // canonical payload hashing and Ed25519 strict verification.
    let scope_hash = deployment_scope_hash(&signed.envelope)?;
    let approvals = signed
        .envelope
        .approval_signatures
        .iter()
        .map(|approval_id| RuntimeApprovalEvidence {
            approval_id: approval_id.clone(),
            approval_class: signed.envelope.approval_class.clone(),
            subject_id: signed.envelope.promotion_id.clone(),
            scope_hash: scope_hash.clone(),
            signer_id: "signature-only-check".to_string(),
            valid_from: signed.envelope.valid_from,
            expires_at: signed.envelope.expires_at,
            revoked_at: None,
        })
        .collect();
    let policy = RuntimeEnvelopePolicy {
        account_id: signed.envelope.account_id.clone(),
        venue: signed.envelope.venue.clone(),
        allowed_instruments: signed.envelope.instruments.clone(),
        allowed_intent_types: signed.envelope.allowed_intent_types.clone(),
        runtime_config_hash: signed.envelope.runtime_config_hash.clone(),
        risk_policy_hash: signed.envelope.risk_policy_hash.clone(),
        max_notional: signed.envelope.max_notional,
        max_symbol_exposure: signed.envelope.max_symbol_exposure,
        max_order_size: signed.envelope.max_order_size,
        max_slippage_bps: signed.envelope.max_slippage_bps,
        approvals,
    };
    key.verify_strict(signed.envelope.payload_hash.as_bytes(), &signature)
        .map_err(|_| GovernanceError::InvalidSignature)?;
    verify_envelope(signed, trusted_keys, &policy, now, |_| false)
}
