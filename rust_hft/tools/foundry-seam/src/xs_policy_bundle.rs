//! Deterministic offline materializer translating MondayV3 `CompileMandateToRustBundle`
//! (`monday.ontology_compiled_bundle.v3_1`) + promoted research `PolicyBundleV1`
//! (`monday.policy_bundle.v1`) + `FrozenXsAllocatorPolicyV1` into a finalized
//! `monday.runtime_bundle.v1` (`RuntimeArtifact::XsPolicy`) and `SignedDeploymentEnvelope`.
//!
//! Strictly fail-closed: rejects incompatible mandates, non-`TargetExposure` archetypes,
//! `live` / `live_small` environments, `NO_PROMOTION` research bundles, failed DSR
//! multiple-testing gates, and any mismatched policy digest.

#![forbid(unsafe_code)]

use crate::bundle_sign::{
    load_signing_key, verify_bundle_envelope_binding, RuntimeBundleAttestation,
};
use crate::mev_bundle::ONTOLOGY_COMPILED_BUNDLE_SCHEMA;
use crate::SeamError;
use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::Signer;
use hft_fs_safety::{read_bound_regular, write_json_atomic, WritePolicy};
use hft_governance_contracts::runtime_bundle::{
    digest as valid_sha256, FrozenXsAllocatorPolicyV1, ManifestId, RuntimeArtifact, RuntimeBundle,
    RuntimeSymbolPrecision, RuntimeXsPolicyStrategy,
};
use hft_governance_contracts::{
    deployment_scope_hash, sign_envelope, AllowedIntentType, ApprovalClass, DeploymentEnvelope,
    SignedDeploymentEnvelope,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const MAX_INPUT_JSON_BYTES: u64 = 16 * 1024 * 1024;
pub const POLICY_BUNDLE_V1_SCHEMA: &str = "monday.policy_bundle.v1";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledRuntimeContractView {
    pub schema_version: String,
    pub environment: String,
    #[serde(default)]
    pub allow_live_execution: bool,
    #[serde(default)]
    pub artifact_kind: String,
    #[serde(default)]
    pub allowed_intent_types: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompiledXsPolicyRiskSpec {
    pub max_gross_leverage: f64,
    pub max_portfolio_notional: f64,
    pub max_symbol_weight: f64,
    pub max_symbol_exposure_usd: f64,
    pub max_order_notional: f64,
    pub max_slippage_bps: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompiledXsPolicyAllocatorSpec {
    #[serde(rename = "artifactKind")]
    pub artifact_kind: String,
    pub venue: Option<String>,
    pub market: Option<String>,
    pub symbols: Vec<String>,
    pub symbol_precisions: Vec<RuntimeSymbolPrecision>,
    #[serde(default)]
    pub starting_balance_usd: Option<f64>,
    #[serde(default)]
    pub allowed_intent_types: Vec<String>,
    pub live_execution_permitted: bool,
    pub risk: CompiledXsPolicyRiskSpec,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledXsMandateBundle {
    pub schema_version: String,
    pub mandate_id: String,
    pub program_id: String,
    pub environment: String,
    pub rust_execution_archetype: String,
    pub compatible: bool,
    #[serde(default)]
    pub compatibility_issues: Vec<String>,
    pub config_digest: String,
    #[serde(default)]
    pub sealed_evaluation_hash: Option<String>,
    pub runtime_contract: CompiledRuntimeContractView,
    #[serde(default)]
    pub xs_policy_allocator_spec: Option<CompiledXsPolicyAllocatorSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PolicyBundleMultipleTestingView {
    pub gate_passed: bool,
    pub effective_trial_count: u64,
    pub deflated_sharpe_ratio: f64,
    pub min_dsr_gate: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResearchPolicyBundleV1View {
    #[serde(alias = "schema_version")]
    pub schema: String,
    pub study_id: String,
    pub dataset_snapshot_digest: String,
    pub promotion_status: String,
    pub promotable: bool,
    pub winning_arm: Option<String>,
    pub policy_bundle_sha256: String,
    #[serde(default)]
    pub winning_allocator_policy_sha256: Option<String>,
    #[serde(default)]
    pub multiple_testing: Option<PolicyBundleMultipleTestingView>,
}

#[derive(Debug, Clone)]
pub struct CompileV3XsPolicyBundleRequest {
    pub mandate_bundle_path: PathBuf,
    pub policy_bundle_path: PathBuf,
    pub allocator_policy_path: PathBuf,
    pub signing_key_path: PathBuf,
    pub key_id: String,
    pub bundle_out_path: PathBuf,
    pub envelope_out_path: PathBuf,
    pub attestation_out_path: Option<PathBuf>,
    pub account_id: Option<String>,
    pub max_order_size_qty: f64,
    pub ttl_seconds: i64,
    pub cross_spread: bool,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileV3XsPolicyBundleOutput {
    pub mandate_id: String,
    pub program_id: String,
    pub study_id: String,
    pub winning_arm: String,
    pub environment: String,
    pub venue: String,
    pub market: String,
    pub symbol_count: usize,
    pub bundle_id: String,
    pub bundle_hash: String,
    pub deployment_id: String,
    pub envelope_payload_hash: String,
    pub envelope_scope_hash: String,
    pub runtime_config_hash: String,
    pub risk_policy_hash: String,
    pub key_id: String,
    pub verifying_key_hex: String,
    pub bundle_out_path: PathBuf,
    pub envelope_out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestation_out_path: Option<PathBuf>,
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn write_python_json_f64(v: f64, out: &mut Vec<u8>) -> Result<(), SeamError> {
    if !v.is_finite() {
        return Err(SeamError::Validation(
            "non-finite float is forbidden in canonical JSON".to_string(),
        ));
    }
    if v.is_sign_negative() {
        out.push(b'-');
    }
    let av = v.abs();
    if av == 0.0 {
        out.extend_from_slice(b"0.0");
        return Ok(());
    }
    let sci = format!("{av:e}");
    let (mant, exp_str) = sci.split_once('e').ok_or_else(|| {
        SeamError::Validation(format!("unexpected float scientific format '{sci}'"))
    })?;
    let exp: i32 = exp_str
        .parse()
        .map_err(|_| SeamError::Validation(format!("invalid float exponent '{exp_str}'")))?;
    let mut digits = String::with_capacity(mant.len());
    for ch in mant.chars() {
        if ch != '.' {
            digits.push(ch);
        }
    }
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if !(-4..16).contains(&exp) {
        out.push(digits.as_bytes()[0]);
        if digits.len() > 1 {
            out.push(b'.');
            out.extend_from_slice(&digits.as_bytes()[1..]);
        }
        out.push(b'e');
        out.push(if exp >= 0 { b'+' } else { b'-' });
        out.extend_from_slice(format!("{:02}", exp.unsigned_abs()).as_bytes());
        return Ok(());
    }
    let pos = exp + 1;
    if pos <= 0 {
        out.extend_from_slice(b"0.");
        for _ in 0..(-pos) {
            out.push(b'0');
        }
        out.extend_from_slice(digits.as_bytes());
    } else if (pos as usize) >= digits.len() {
        out.extend_from_slice(digits.as_bytes());
        for _ in 0..((pos as usize) - digits.len()) {
            out.push(b'0');
        }
        out.extend_from_slice(b".0");
    } else {
        let split = pos as usize;
        out.extend_from_slice(&digits.as_bytes()[..split]);
        out.push(b'.');
        out.extend_from_slice(&digits.as_bytes()[split..]);
    }
    Ok(())
}

fn write_canonical_sorted_json(
    val: &serde_json::Value,
    include_nulls: bool,
    out: &mut Vec<u8>,
) -> Result<(), SeamError> {
    match val {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&str, &serde_json::Value)> = map
                .iter()
                .filter(|(_, v)| include_nulls || !v.is_null())
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            entries.sort_by_key(|(a, _)| *a);
            out.push(b'{');
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k)?;
                out.push(b':');
                write_canonical_sorted_json(v, include_nulls, out)?;
            }
            out.push(b'}');
        }
        serde_json::Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_sorted_json(item, include_nulls, out)?;
            }
            out.push(b']');
        }
        serde_json::Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                out.extend_from_slice(i.to_string().as_bytes());
            } else if let Some(u) = num.as_u64() {
                out.extend_from_slice(u.to_string().as_bytes());
            } else if let Some(f) = num.as_f64() {
                write_python_json_f64(f, out)?;
            } else {
                serde_json::to_writer(out, num)?;
            }
        }
        other => {
            serde_json::to_writer(out, other)?;
        }
    }
    Ok(())
}

/// Recomputes the canonical `policy_sha256` of a `FrozenXsAllocatorPolicyV1` JSON document
/// (matching Python `build_frozen_xs_allocator_policy_v1`'s sorted compact JSON SHA-256
/// over all non-null fields excluding `policy_sha256`).
pub fn compute_canonical_xs_allocator_policy_sha256(
    allocator_json_bytes: &[u8],
) -> Result<String, SeamError> {
    let mut val: serde_json::Value = serde_json::from_slice(allocator_json_bytes)?;
    let obj = val.as_object_mut().ok_or_else(|| {
        SeamError::Validation("FrozenXsAllocatorPolicyV1 must be a JSON object".to_string())
    })?;
    obj.remove("policy_sha256");
    let mut canonical = Vec::with_capacity(allocator_json_bytes.len());
    write_canonical_sorted_json(&val, false, &mut canonical)?;
    Ok(sha256_hex_bytes(&canonical))
}

/// Recomputes the canonical `policy_bundle_sha256` of a `PolicyBundleV1` JSON document
/// (matching Python `build_policy_bundle_v1`'s `json.dumps(payload_without_hash, sort_keys=True, separators=(",", ":"))`
/// SHA-256 over all fields including explicit `null` values, excluding `policy_bundle_sha256`).
pub fn compute_canonical_policy_bundle_sha256(
    policy_bundle_json_bytes: &[u8],
) -> Result<String, SeamError> {
    let mut val: serde_json::Value = serde_json::from_slice(policy_bundle_json_bytes)?;
    let obj = val.as_object_mut().ok_or_else(|| {
        SeamError::Validation("PolicyBundleV1 must be a JSON object".to_string())
    })?;
    obj.remove("policy_bundle_sha256");
    let mut canonical = Vec::with_capacity(policy_bundle_json_bytes.len());
    write_canonical_sorted_json(&val, true, &mut canonical)?;
    Ok(sha256_hex_bytes(&canonical))
}

fn sha256_domain_tagged(domain: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    for part in parts {
        hasher.update(b"\x00");
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn sanitize_manifest_id(study_id: &str, dataset_digest: &str) -> Result<ManifestId, SeamError> {
    let clean: String = study_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(36)
        .collect();
    let prefix = clean.trim_matches('-');
    let stem = if prefix.is_empty() { "xs-ds" } else { prefix };
    let short_sha = &dataset_digest[..16];
    ManifestId::new(format!("{stem}-{short_sha}")).map_err(|err| {
        SeamError::Validation(format!("failed to build dataset ManifestId: {err}"))
    })
}

pub fn compile_v3_xs_policy_bundle(
    req: &CompileV3XsPolicyBundleRequest,
) -> Result<CompileV3XsPolicyBundleOutput, SeamError> {
    if req.key_id.trim().is_empty() {
        return Err(SeamError::Validation("key_id cannot be empty".to_string()));
    }
    if !(60..=7_776_000).contains(&req.ttl_seconds) {
        return Err(SeamError::Validation(format!(
            "ttl_seconds must be within [60, 7776000], got {}",
            req.ttl_seconds
        )));
    }
    if !req.max_order_size_qty.is_finite() || req.max_order_size_qty <= 0.0 {
        return Err(SeamError::Validation(
            "max_order_size_qty must be finite and > 0".to_string(),
        ));
    }

    let mandate_bytes = read_bound_regular(&req.mandate_bundle_path, MAX_INPUT_JSON_BYTES)?;
    let policy_bundle_bytes = read_bound_regular(&req.policy_bundle_path, MAX_INPUT_JSON_BYTES)?;
    let allocator_bytes = read_bound_regular(&req.allocator_policy_path, MAX_INPUT_JSON_BYTES)?;

    let mandate: CompiledXsMandateBundle = serde_json::from_slice(&mandate_bytes)?;
    let research_pb: ResearchPolicyBundleV1View = serde_json::from_slice(&policy_bundle_bytes)?;
    let allocator_policy: FrozenXsAllocatorPolicyV1 = serde_json::from_slice(&allocator_bytes)?;

    // 1. Validate MondayV3 compiled mandate invariants (strictly Shadow/Paper TargetExposure)
    if mandate.schema_version != ONTOLOGY_COMPILED_BUNDLE_SCHEMA {
        return Err(SeamError::Schema(format!(
            "expected mandate schemaVersion '{ONTOLOGY_COMPILED_BUNDLE_SCHEMA}', got '{}'",
            mandate.schema_version
        )));
    }
    if !mandate.compatible || !mandate.compatibility_issues.is_empty() {
        return Err(SeamError::Validation(format!(
            "refusing incompatible MondayV3 mandate '{}': {:?}",
            mandate.mandate_id, mandate.compatibility_issues
        )));
    }
    if mandate.mandate_id.trim().is_empty() || mandate.program_id.trim().is_empty() {
        return Err(SeamError::Validation(
            "mandate mandateId and programId must be non-empty".to_string(),
        ));
    }
    if mandate.rust_execution_archetype != "TargetExposure" {
        return Err(SeamError::Validation(format!(
            "expected TargetExposure archetype for XsPolicy, got '{}'",
            mandate.rust_execution_archetype
        )));
    }
    let (approval_class, start_intent, start_intent_str) = match mandate.environment.as_str() {
        "shadow" => (ApprovalClass::Shadow, AllowedIntentType::StartShadow, "StartShadow"),
        "paper" => (ApprovalClass::Paper, AllowedIntentType::StartPaper, "StartPaper"),
        other => {
            return Err(SeamError::Validation(format!(
                "XsPolicy materializer only allows shadow or paper mandates; rejected environment '{other}'"
            )))
        }
    };
    if mandate.runtime_contract.schema_version != "monday.runtime_bundle.v1"
        || mandate.runtime_contract.environment != mandate.environment
        || mandate.runtime_contract.artifact_kind != "XsPolicy"
        || mandate.runtime_contract.allow_live_execution
    {
        return Err(SeamError::Validation(
            "XsPolicy mandate runtimeContract must match monday.runtime_bundle.v1, mandate environment, artifactKind=XsPolicy, and allowLiveExecution=false"
                .to_string(),
        ));
    }
    if !mandate.runtime_contract.allowed_intent_types.is_empty()
        && (!mandate
            .runtime_contract
            .allowed_intent_types
            .iter()
            .any(|s| s == "LoadAllocatorPolicy")
            || !mandate
                .runtime_contract
                .allowed_intent_types
                .iter()
                .any(|s| s == start_intent_str)
            || mandate
                .runtime_contract
                .allowed_intent_types
                .iter()
                .any(|s| s == "StartLiveSmall" || s == "StartLive"))
    {
        return Err(SeamError::Validation(format!(
            "runtimeContract.allowedIntentTypes {:?} does not authorize ['LoadAllocatorPolicy', '{start_intent_str}']",
            mandate.runtime_contract.allowed_intent_types
        )));
    }
    if !valid_sha256(&mandate.config_digest) {
        return Err(SeamError::Validation(
            "mandate configDigest must be 64 lowercase hex chars".to_string(),
        ));
    }
    let sealed_eval_hash = mandate
        .sealed_evaluation_hash
        .as_deref()
        .filter(|h| valid_sha256(h))
        .ok_or_else(|| {
            SeamError::Validation(
                "mandate requires a valid 64-hex sealedEvaluationHash before RuntimeBundle materialization"
                    .to_string(),
            )
        })?
        .to_string();

    let xs_spec = mandate.xs_policy_allocator_spec.as_ref().ok_or_else(|| {
        SeamError::Validation("mandate missing xsPolicyAllocatorSpec".to_string())
    })?;
    if xs_spec.live_execution_permitted || xs_spec.artifact_kind != "XsPolicy" {
        return Err(SeamError::Validation(
            "xsPolicyAllocatorSpec must be XsPolicy with live_execution_permitted=false"
                .to_string(),
        ));
    }
    if !xs_spec
        .allowed_intent_types
        .iter()
        .any(|s| s == "LoadAllocatorPolicy")
        || !xs_spec
            .allowed_intent_types
            .iter()
            .any(|s| s == start_intent_str)
        || xs_spec
            .allowed_intent_types
            .iter()
            .any(|s| s == "StartLiveSmall" || s == "StartLive")
    {
        return Err(SeamError::Validation(format!(
            "xsPolicyAllocatorSpec.allowed_intent_types {:?} does not authorize ['LoadAllocatorPolicy', '{start_intent_str}']",
            xs_spec.allowed_intent_types
        )));
    }
    let venue = xs_spec
        .venue
        .as_deref()
        .ok_or_else(|| SeamError::Validation("xsPolicyAllocatorSpec missing venue".to_string()))?
        .to_string();
    let market = xs_spec
        .market
        .as_deref()
        .ok_or_else(|| SeamError::Validation("xsPolicyAllocatorSpec missing market".to_string()))?
        .to_string();
    if !xs_spec.risk.max_portfolio_notional.is_finite()
        || xs_spec.risk.max_portfolio_notional <= 0.0
        || !xs_spec.risk.max_symbol_exposure_usd.is_finite()
        || xs_spec.risk.max_symbol_exposure_usd <= 0.0
        || !xs_spec.risk.max_slippage_bps.is_finite()
        || xs_spec.risk.max_slippage_bps < 0.0
    {
        return Err(SeamError::Validation(
            "mandate risk max_portfolio_notional, max_symbol_exposure_usd, and max_slippage_bps must be finite and valid"
                .to_string(),
        ));
    }
    let starting_balance_usd = xs_spec
        .starting_balance_usd
        .unwrap_or(xs_spec.risk.max_portfolio_notional);
    if !starting_balance_usd.is_finite() || starting_balance_usd <= 0.0 {
        return Err(SeamError::Validation(
            "starting_balance_usd must be finite and > 0".to_string(),
        ));
    }
    if !xs_spec.risk.max_gross_leverage.is_finite()
        || xs_spec.risk.max_gross_leverage <= 0.0
        || xs_spec.risk.max_gross_leverage > 5.0
        || !xs_spec.risk.max_symbol_weight.is_finite()
        || xs_spec.risk.max_symbol_weight <= 0.0
        || xs_spec.risk.max_symbol_weight > 1.0
        || !xs_spec.risk.max_order_notional.is_finite()
        || xs_spec.risk.max_order_notional <= 0.0
    {
        return Err(SeamError::Validation(
            "mandate risk max_gross_leverage, max_symbol_weight, and max_order_notional must be finite and positive"
                .to_string(),
        ));
    }

    // 2. Validate Research PolicyBundleV1 content-addressed digest, promotion & DSR multiple-testing gate
    if research_pb.schema != POLICY_BUNDLE_V1_SCHEMA {
        return Err(SeamError::Schema(format!(
            "expected research policy bundle schema '{POLICY_BUNDLE_V1_SCHEMA}', got '{}'",
            research_pb.schema
        )));
    }
    if !valid_sha256(&research_pb.dataset_snapshot_digest)
        || !valid_sha256(&research_pb.policy_bundle_sha256)
    {
        return Err(SeamError::Validation(
            "PolicyBundleV1 dataset_snapshot_digest and policy_bundle_sha256 must be 64-hex SHA-256"
                .to_string(),
        ));
    }
    let recomputed_pb_sha = compute_canonical_policy_bundle_sha256(&policy_bundle_bytes)?;
    if recomputed_pb_sha != research_pb.policy_bundle_sha256 {
        return Err(SeamError::Validation(format!(
            "PolicyBundleV1 payload digest '{recomputed_pb_sha}' does not match self-declared policy_bundle_sha256 '{}'",
            research_pb.policy_bundle_sha256
        )));
    }
    if !research_pb.promotable || research_pb.promotion_status != "PROMOTED_TO_SHADOW_CANDIDATE" {
        return Err(SeamError::Validation(format!(
            "refusing unpromoted research PolicyBundleV1 (status='{}', promotable={})",
            research_pb.promotion_status, research_pb.promotable
        )));
    }
    let winning_arm = research_pb
        .winning_arm
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            SeamError::Validation("promoted PolicyBundleV1 missing winning_arm".to_string())
        })?
        .to_string();
    let mt = research_pb.multiple_testing.as_ref().ok_or_else(|| {
        SeamError::Validation(
            "PolicyBundleV1 missing required multiple_testing Deflated Sharpe Ratio evidence"
                .to_string(),
        )
    })?;
    if !mt.gate_passed
        || !mt.deflated_sharpe_ratio.is_finite()
        || !mt.min_dsr_gate.is_finite()
        || mt.deflated_sharpe_ratio < mt.min_dsr_gate
    {
        return Err(SeamError::Validation(format!(
            "PolicyBundleV1 failed Deflated Sharpe multiple-testing gate (dsr={:.4} < min={:.4}, trials={})",
            mt.deflated_sharpe_ratio, mt.min_dsr_gate, mt.effective_trial_count
        )));
    }

    // 3. Validate FrozenXsAllocatorPolicyV1 and cross-check digest + mandate risk ceiling binding
    allocator_policy
        .validate()
        .map_err(|err| SeamError::Validation(format!("invalid FrozenXsAllocatorPolicyV1: {err}")))?;
    if allocator_policy.optimizer.max_gross_leverage > xs_spec.risk.max_gross_leverage + 1e-9 {
        return Err(SeamError::Validation(format!(
            "FrozenXsAllocatorPolicyV1 max_gross_leverage ({:.4}) exceeds mandate risk.max_gross_leverage ({:.4})",
            allocator_policy.optimizer.max_gross_leverage, xs_spec.risk.max_gross_leverage
        )));
    }
    if allocator_policy.optimizer.max_symbol_weight > xs_spec.risk.max_symbol_weight + 1e-9 {
        return Err(SeamError::Validation(format!(
            "FrozenXsAllocatorPolicyV1 max_symbol_weight ({:.4}) exceeds mandate risk.max_symbol_weight ({:.4})",
            allocator_policy.optimizer.max_symbol_weight, xs_spec.risk.max_symbol_weight
        )));
    }
    let recomputed_pol_sha = compute_canonical_xs_allocator_policy_sha256(&allocator_bytes)?;
    if recomputed_pol_sha != allocator_policy.policy_sha256 {
        return Err(SeamError::Validation(format!(
            "FrozenXsAllocatorPolicyV1 payload digest '{recomputed_pol_sha}' does not match self-declared policy_sha256 '{}'",
            allocator_policy.policy_sha256
        )));
    }
    let expected_pol_sha = research_pb
        .winning_allocator_policy_sha256
        .as_deref()
        .map(str::trim)
        .filter(|h| valid_sha256(h))
        .ok_or_else(|| {
            SeamError::Validation(
                "promoted PolicyBundleV1 missing valid 64-hex winning_allocator_policy_sha256"
                    .to_string(),
            )
        })?;
    if recomputed_pol_sha != expected_pol_sha {
        return Err(SeamError::Validation(format!(
            "FrozenXsAllocatorPolicyV1 canonical digest '{recomputed_pol_sha}' != PolicyBundleV1 winning_allocator_policy_sha256 '{expected_pol_sha}'"
        )));
    }

    // 4. Construct and finalize RuntimeBundle (`monday.runtime_bundle.v1`)
    let study_id = research_pb.study_id.trim().to_string();
    let precommit_id = format!("{venue}-xs-policy-precommit:{study_id}");
    let strategy = RuntimeXsPolicyStrategy {
        study_id: study_id.clone(),
        precommit_id,
        venue: venue.clone(),
        market: market.clone(),
        symbols: xs_spec.symbols.clone(),
        symbol_precisions: xs_spec.symbol_precisions.clone(),
        starting_balance_usd,
        cross_spread: req.cross_spread,
        policy: allocator_policy.clone(),
    };
    let candidate_id = format!("sv:{}:{}", study_id, winning_arm);
    let bundle_id = format!(
        "bundle:{}:{}",
        mandate.mandate_id.trim(),
        &research_pb.policy_bundle_sha256[..12]
    );
    let candidate_content_hash = sha256_hex_bytes(&allocator_bytes);
    let source_bundle_hash = sha256_domain_tagged(
        "monday.v3_xs_source_bundle.v1",
        &[
            &sha256_hex_bytes(&mandate_bytes),
            &sha256_hex_bytes(&policy_bundle_bytes),
            &candidate_content_hash,
        ],
    );
    let eval_proto_hash = sha256_domain_tagged(
        "monday.xs_eval_protocol.v1",
        &[&study_id, &research_pb.dataset_snapshot_digest],
    );
    let eval_cfg_hash = sha256_domain_tagged(
        "monday.xs_eval_config.v1",
        &[&mandate.program_id, &allocator_policy.policy_sha256],
    );
    let dataset_manifest_id =
        sanitize_manifest_id(&study_id, &research_pb.dataset_snapshot_digest)?;

    let finalized_bundle = RuntimeBundle {
        schema_version: "monday.runtime_bundle.v1".to_string(),
        source_bundle_hash,
        bundle_id: bundle_id.clone(),
        candidate_id: candidate_id.clone(),
        candidate_content_hash,
        dataset_manifest_id,
        evaluator_version: "purged-wf-dsr-v1".to_string(),
        evaluation_protocol_hash: eval_proto_hash,
        evaluator_config_hash: eval_cfg_hash,
        evaluation_metrics_hash: research_pb.policy_bundle_sha256.clone(),
        sealed_evaluation_hash: sealed_eval_hash,
        artifact: RuntimeArtifact::XsPolicy {
            strategy: Box::new(strategy.clone()),
        },
        bundle_hash: String::new(),
        created_at: req.now,
    }
    .finalize()?;

    let signing_key = load_signing_key(&req.signing_key_path)?;
    let verifying_key_hex = hex::encode(signing_key.verifying_key().to_bytes());

    let out_policy = WritePolicy::default()
        .with_create_parent(true)
        .with_sync_parent(true);
    write_json_atomic(&req.bundle_out_path, &finalized_bundle, out_policy)?;

    if let Some(att_path) = &req.attestation_out_path {
        let sig = signing_key.sign(finalized_bundle.bundle_hash.as_bytes());
        let att = RuntimeBundleAttestation {
            schema_version: finalized_bundle.schema_version.clone(),
            bundle_id: finalized_bundle.bundle_id.clone(),
            bundle_hash: finalized_bundle.bundle_hash.clone(),
            key_id: req.key_id.clone(),
            signature_hex: hex::encode(sig.to_bytes()),
        };
        write_json_atomic(att_path, &att, out_policy)?;
    }

    // 5. Construct and sign matching Shadow/Paper DeploymentEnvelope bounded by min(mandate, policy)
    let eff_max_gross_lev = xs_spec
        .risk
        .max_gross_leverage
        .min(allocator_policy.optimizer.max_gross_leverage);
    let eff_max_sym_weight = xs_spec
        .risk
        .max_symbol_weight
        .min(allocator_policy.optimizer.max_symbol_weight);
    let strategy_max_gross_usd = starting_balance_usd * eff_max_gross_lev;
    let strategy_max_sym_usd = starting_balance_usd * eff_max_sym_weight;
    let max_notional = xs_spec
        .risk
        .max_portfolio_notional
        .min(strategy_max_gross_usd)
        .max(0.0);
    let max_symbol_exposure = xs_spec
        .risk
        .max_symbol_exposure_usd
        .min(strategy_max_sym_usd)
        .min(xs_spec.risk.max_order_notional)
        .max(0.0);
    let max_slippage_bps = xs_spec.risk.max_slippage_bps.max(0.0);

    let runtime_config_hash = mandate.config_digest.clone();
    let risk_policy_hash = sha256_domain_tagged(
        "monday.v3_xs_risk_policy.v1",
        &[
            &mandate.mandate_id,
            &format!("{max_notional:.8}"),
            &format!("{max_symbol_exposure:.8}"),
            &format!("{:.8}", xs_spec.risk.max_order_notional),
            &format!("{max_slippage_bps:.8}"),
        ],
    );
    let promotion_manifest_hash = sha256_domain_tagged(
        "monday.v3_xs_promotion.v1",
        &[
            &mandate.mandate_id,
            &research_pb.policy_bundle_sha256,
            &finalized_bundle.bundle_hash,
        ],
    );
    let account_id = req
        .account_id
        .clone()
        .unwrap_or_else(|| format!("{venue}_xs_{}", mandate.environment));
    let deployment_id = format!(
        "dep:{}:{}",
        mandate.mandate_id.trim(),
        &finalized_bundle.bundle_hash[..12]
    );
    let expires_at = req.now + Duration::seconds(req.ttl_seconds);

    let unsigned_envelope = DeploymentEnvelope {
        deployment_id: deployment_id.clone(),
        asset_revision_id: candidate_id,
        promotion_id: format!("promo:{}:{}", study_id, winning_arm),
        promotion_manifest_hash,
        bundle_id: finalized_bundle.bundle_id.clone(),
        bundle_hash: finalized_bundle.bundle_hash.clone(),
        runtime_config_hash: runtime_config_hash.clone(),
        risk_policy_hash: risk_policy_hash.clone(),
        account_id,
        venue: venue.clone(),
        instruments: xs_spec.symbols.clone(),
        allowed_intent_types: vec![AllowedIntentType::LoadAllocatorPolicy, start_intent],
        max_notional,
        max_symbol_exposure,
        max_order_size: req.max_order_size_qty,
        max_slippage_bps,
        valid_from: req.now,
        expires_at,
        nonce: format!("nonce:{}:{}", mandate.mandate_id.trim(), req.now.timestamp()),
        approval_class,
        approval_signatures: vec![format!("foundry-v3:{}:{}", mandate.mandate_id, req.key_id)],
        payload_hash: String::new(),
    };

    let signed_envelope: SignedDeploymentEnvelope =
        sign_envelope(unsigned_envelope, &req.key_id, &signing_key)?;
    verify_bundle_envelope_binding(&finalized_bundle, &signed_envelope.envelope)?;
    let scope_hash = deployment_scope_hash(&signed_envelope.envelope)?;
    write_json_atomic(&req.envelope_out_path, &signed_envelope, out_policy)?;

    Ok(CompileV3XsPolicyBundleOutput {
        mandate_id: mandate.mandate_id,
        program_id: mandate.program_id,
        study_id,
        winning_arm,
        environment: mandate.environment,
        venue,
        market,
        symbol_count: xs_spec.symbols.len(),
        bundle_id: finalized_bundle.bundle_id,
        bundle_hash: finalized_bundle.bundle_hash,
        deployment_id,
        envelope_payload_hash: signed_envelope.envelope.payload_hash,
        envelope_scope_hash: scope_hash,
        runtime_config_hash,
        risk_policy_hash,
        key_id: req.key_id.clone(),
        verifying_key_hex,
        bundle_out_path: req.bundle_out_path.clone(),
        envelope_out_path: req.envelope_out_path.clone(),
        attestation_out_path: req.attestation_out_path.clone(),
    })
}
