use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::Path;
use subtle::ConstantTimeEq;

use crate::spec::{
    spec_for_profile, spec_sha256, DeepWickSpec, ExecutionMode, StrategyProfile, SPEC_VERSION,
};
use crate::storage::{atomic_write_json, safe_read_text};
use crate::{round_n, DeepWickError, DwResult};

type HmacSha256 = Hmac<Sha256>;

pub fn parse_iso_utc(ts: &str) -> DwResult<DateTime<Utc>> {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        return Err(DeepWickError::Envelope(
            "timestamp must be a non-empty ISO-8601 string".to_string(),
        ));
    }
    let dt = DateTime::parse_from_rfc3339(trimmed).map_err(|err| {
        DeepWickError::Envelope(format!("invalid ISO-8601 timestamp {ts:?}: {err}"))
    })?;
    Ok(dt.with_timezone(&Utc))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveSmallEnvelope {
    pub account_id: String,
    pub daily_new_entry_halt_usd: f64,
    pub envelope_id: String,
    pub expires_at_utc: String,
    pub hmac_sha256: String,
    pub issued_at_utc: String,
    pub max_concurrent: usize,
    pub max_nav_usd: f64,
    pub max_order_usd: f64,
    pub max_slippage_bps: f64,
    pub mode: String,
    pub profile: String,
    pub spec_sha256: String,
    pub spec_version: String,
    pub venue: String,
}

#[derive(Debug, Serialize)]
struct CanonicalEnvelopePayload<'a> {
    account_id: &'a str,
    daily_new_entry_halt_usd: f64,
    envelope_id: &'a str,
    expires_at_utc: &'a str,
    issued_at_utc: &'a str,
    max_concurrent: usize,
    max_nav_usd: f64,
    max_order_usd: f64,
    max_slippage_bps: f64,
    mode: &'a str,
    profile: &'a str,
    spec_sha256: &'a str,
    spec_version: &'a str,
    venue: &'a str,
}

impl LiveSmallEnvelope {
    pub fn canonical_payload_bytes(&self) -> DwResult<Vec<u8>> {
        let payload = CanonicalEnvelopePayload {
            account_id: &self.account_id,
            daily_new_entry_halt_usd: round_n(self.daily_new_entry_halt_usd, 6),
            envelope_id: &self.envelope_id,
            expires_at_utc: &self.expires_at_utc,
            issued_at_utc: &self.issued_at_utc,
            max_concurrent: self.max_concurrent,
            max_nav_usd: round_n(self.max_nav_usd, 6),
            max_order_usd: round_n(self.max_order_usd, 6),
            max_slippage_bps: round_n(self.max_slippage_bps, 6),
            mode: &self.mode,
            profile: &self.profile,
            spec_sha256: &self.spec_sha256,
            spec_version: &self.spec_version,
            venue: &self.venue,
        };
        serde_json::to_vec(&payload).map_err(|err| {
            DeepWickError::Envelope(format!(
                "serialize canonical envelope payload failed: {err}"
            ))
        })
    }

    pub fn validate_structural_fields(&self) -> DwResult<()> {
        let req_strs = [
            ("envelope_id", &self.envelope_id),
            ("mode", &self.mode),
            ("venue", &self.venue),
            ("account_id", &self.account_id),
            ("profile", &self.profile),
            ("spec_version", &self.spec_version),
            ("spec_sha256", &self.spec_sha256),
            ("issued_at_utc", &self.issued_at_utc),
            ("expires_at_utc", &self.expires_at_utc),
            ("hmac_sha256", &self.hmac_sha256),
        ];
        for (name, val) in req_strs {
            if val.trim().is_empty() {
                return Err(DeepWickError::Envelope(format!(
                    "envelope missing required non-empty string field '{name}'"
                )));
            }
        }
        for (name, val) in [
            ("max_nav_usd", self.max_nav_usd),
            ("max_order_usd", self.max_order_usd),
            ("daily_new_entry_halt_usd", self.daily_new_entry_halt_usd),
            ("max_slippage_bps", self.max_slippage_bps),
        ] {
            if !(val.is_finite() && val > 0.0) {
                return Err(DeepWickError::Envelope(format!(
                    "{name} must be finite and > 0: {val}"
                )));
            }
        }
        if self.max_concurrent == 0 {
            return Err(DeepWickError::Envelope(
                "max_concurrent must be a positive integer: 0".to_string(),
            ));
        }
        Ok(())
    }
}

pub fn compute_envelope_hmac(envelope: &LiveSmallEnvelope, hmac_secret: &str) -> DwResult<String> {
    let secret = hmac_secret.trim();
    if secret.is_empty() {
        return Err(DeepWickError::Envelope(
            "MONDAY_ENVELOPE_HMAC_KEY must be non-empty".to_string(),
        ));
    }
    let payload = envelope.canonical_payload_bytes()?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|err| DeepWickError::Envelope(format!("init HMAC-SHA256 failed: {err}")))?;
    mac.update(&payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

#[derive(Debug, Clone)]
pub struct SignEnvelopeRequest {
    pub account_id: String,
    pub profile: StrategyProfile,
    pub max_nav_usd: f64,
    pub max_order_usd: f64,
    pub max_concurrent: usize,
    pub daily_new_entry_halt_usd: f64,
    pub max_slippage_bps: f64,
    pub valid_days: i64,
    pub hmac_secret: String,
    pub now_utc: DateTime<Utc>,
    pub envelope_id: Option<String>,
}

pub fn sign_envelope(req: &SignEnvelopeRequest) -> DwResult<LiveSmallEnvelope> {
    if req.valid_days <= 0 || req.valid_days > 90 {
        return Err(DeepWickError::Envelope(format!(
            "valid_days must be in 1..90: {}",
            req.valid_days
        )));
    }
    let spec = spec_for_profile(req.profile);
    let exp = req.now_utc + Duration::days(req.valid_days);
    let eid = req.envelope_id.clone().unwrap_or_else(|| {
        format!(
            "env-{}-{}",
            req.profile.as_str(),
            req.now_utc.format("%Y%m%dT%H%M%SZ")
        )
    });
    let mut env = LiveSmallEnvelope {
        envelope_id: eid,
        mode: ExecutionMode::LiveSmall.as_str().to_string(),
        venue: "bybit".to_string(),
        account_id: req.account_id.trim().to_string(),
        profile: req.profile.as_str().to_string(),
        spec_version: SPEC_VERSION.to_string(),
        spec_sha256: spec_sha256(req.profile)?,
        issued_at_utc: req.now_utc.to_rfc3339(),
        expires_at_utc: exp.to_rfc3339(),
        max_nav_usd: req.max_nav_usd,
        max_order_usd: req.max_order_usd,
        max_concurrent: req.max_concurrent,
        daily_new_entry_halt_usd: req.daily_new_entry_halt_usd,
        max_slippage_bps: req.max_slippage_bps,
        hmac_sha256: "pending".to_string(),
    };
    env.hmac_sha256 = compute_envelope_hmac(&env, &req.hmac_secret)?;
    verify_envelope(
        &env,
        &VerifyEnvelopeParams {
            expected_profile: req.profile,
            hmac_secret: &req.hmac_secret,
            now_utc: req.now_utc,
            authenticated_account_id: None,
            nav_usd: None,
            allow_nav_above_cap_for_reduce_only: false,
            spec: Some(spec),
        },
    )?;
    Ok(env)
}

#[derive(Debug, Clone)]
pub struct VerifyEnvelopeParams<'a> {
    pub expected_profile: StrategyProfile,
    pub hmac_secret: &'a str,
    pub now_utc: DateTime<Utc>,
    pub authenticated_account_id: Option<&'a str>,
    pub nav_usd: Option<f64>,
    pub allow_nav_above_cap_for_reduce_only: bool,
    pub spec: Option<DeepWickSpec>,
}

fn ct_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    bool::from(ab.ct_eq(bb))
}

pub fn verify_envelope(
    envelope: &LiveSmallEnvelope,
    params: &VerifyEnvelopeParams<'_>,
) -> DwResult<()> {
    envelope.validate_structural_fields()?;
    let eff_spec = params
        .spec
        .unwrap_or_else(|| spec_for_profile(params.expected_profile));

    if envelope.mode != ExecutionMode::LiveSmall.as_str() {
        return Err(DeepWickError::Envelope(format!(
            "envelope mode mismatch: {}",
            envelope.mode
        )));
    }
    if envelope.venue != "bybit" {
        return Err(DeepWickError::Envelope(format!(
            "envelope venue mismatch: {}",
            envelope.venue
        )));
    }
    if envelope.profile != params.expected_profile.as_str() {
        return Err(DeepWickError::Envelope(format!(
            "envelope profile {} != expected {}",
            envelope.profile,
            params.expected_profile.as_str()
        )));
    }
    if envelope.spec_version != SPEC_VERSION {
        return Err(DeepWickError::Envelope(format!(
            "envelope spec_version mismatch: {}",
            envelope.spec_version
        )));
    }
    let expected_sha = spec_sha256(params.expected_profile)?;
    if envelope.spec_sha256 != expected_sha {
        return Err(DeepWickError::Envelope(format!(
            "envelope spec_sha256 mismatch: {} != {expected_sha}",
            envelope.spec_sha256
        )));
    }
    let issued_dt = parse_iso_utc(&envelope.issued_at_utc)?;
    let exp_dt = parse_iso_utc(&envelope.expires_at_utc)?;
    if exp_dt <= issued_dt {
        return Err(DeepWickError::Envelope(
            "envelope expires_at_utc must be strictly after issued_at_utc".to_string(),
        ));
    }
    if params.now_utc >= exp_dt {
        return Err(DeepWickError::Envelope(format!(
            "envelope expired at {}",
            envelope.expires_at_utc
        )));
    }
    if envelope.max_nav_usd < eff_spec.min_nav_usd || envelope.max_nav_usd > eff_spec.max_nav_usd {
        return Err(DeepWickError::Envelope(format!(
            "envelope max_nav_usd {} outside [{}, {}]",
            envelope.max_nav_usd, eff_spec.min_nav_usd, eff_spec.max_nav_usd
        )));
    }
    if envelope.max_order_usd > eff_spec.max_order_usd_cap {
        return Err(DeepWickError::Envelope(format!(
            "envelope max_order_usd {} > spec cap {}",
            envelope.max_order_usd, eff_spec.max_order_usd_cap
        )));
    }
    if envelope.max_concurrent > eff_spec.max_concurrent {
        return Err(DeepWickError::Envelope(format!(
            "envelope max_concurrent {} > spec cap {}",
            envelope.max_concurrent, eff_spec.max_concurrent
        )));
    }
    if envelope.daily_new_entry_halt_usd > eff_spec.daily_new_entry_halt_usd {
        return Err(DeepWickError::Envelope(format!(
            "envelope daily_new_entry_halt_usd {} > spec cap {}",
            envelope.daily_new_entry_halt_usd, eff_spec.daily_new_entry_halt_usd
        )));
    }
    if envelope.max_slippage_bps > eff_spec.max_slippage_bps {
        return Err(DeepWickError::Envelope(format!(
            "envelope max_slippage_bps {} > spec cap {}",
            envelope.max_slippage_bps, eff_spec.max_slippage_bps
        )));
    }
    if let Some(auth_raw) = params.authenticated_account_id {
        let auth_id = auth_raw.trim();
        if auth_id.is_empty() || !ct_str_eq(&envelope.account_id, auth_id) {
            return Err(DeepWickError::Envelope(format!(
                "authenticated Bybit account '{auth_id}' does not match envelope account_id '{}'",
                envelope.account_id
            )));
        }
    }
    if let Some(nav) = params.nav_usd {
        if !(nav.is_finite() && nav > 0.0) {
            return Err(DeepWickError::Envelope(format!(
                "invalid live nav_usd: {nav}"
            )));
        }
        if !params.allow_nav_above_cap_for_reduce_only && nav > envelope.max_nav_usd {
            return Err(DeepWickError::Envelope(format!(
                "live nav_usd {nav:.2} exceeds envelope max_nav_usd {:.2}",
                envelope.max_nav_usd
            )));
        }
        if !params.allow_nav_above_cap_for_reduce_only && nav < eff_spec.min_nav_usd {
            return Err(DeepWickError::Envelope(format!(
                "live nav_usd {nav:.2} below spec min_nav_usd {:.2}",
                eff_spec.min_nav_usd
            )));
        }
    }
    let expected_sig = compute_envelope_hmac(envelope, params.hmac_secret)?;
    if !ct_str_eq(&envelope.hmac_sha256, &expected_sig) {
        return Err(DeepWickError::Envelope(
            "envelope HMAC-SHA256 signature verification failed".to_string(),
        ));
    }
    Ok(())
}

pub fn load_envelope(path: &Path) -> DwResult<LiveSmallEnvelope> {
    let text = safe_read_text(path)?;
    let env: LiveSmallEnvelope = serde_json::from_str(&text).map_err(|err| {
        DeepWickError::Envelope(format!(
            "failed to parse envelope {}: {err}",
            path.display()
        ))
    })?;
    env.validate_structural_fields()?;
    Ok(env)
}

pub fn save_envelope(path: &Path, envelope: &LiveSmallEnvelope) -> DwResult<()> {
    atomic_write_json(path, envelope, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const TEST_HMAC: &str = "unit-test-hmac-secret-0123456789abcdef";

    #[test]
    fn sign_verify_and_fail_closed_checks() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let env = sign_envelope(&SignEnvelopeRequest {
            account_id: "226708813".to_string(),
            profile: StrategyProfile::DeepWick1803xLev,
            max_nav_usd: 500.0,
            max_order_usd: 165.0,
            max_concurrent: 2,
            daily_new_entry_halt_usd: 10.0,
            max_slippage_bps: 35.0,
            valid_days: 30,
            hmac_secret: TEST_HMAC.to_string(),
            now_utc: now,
            envelope_id: Some("env-test-1".to_string()),
        })
        .unwrap();

        verify_envelope(
            &env,
            &VerifyEnvelopeParams {
                expected_profile: StrategyProfile::DeepWick1803xLev,
                hmac_secret: TEST_HMAC,
                now_utc: now,
                authenticated_account_id: Some("226708813"),
                nav_usd: Some(99.41),
                allow_nav_above_cap_for_reduce_only: false,
                spec: None,
            },
        )
        .unwrap();

        // Wrong HMAC fails closed
        assert!(verify_envelope(
            &env,
            &VerifyEnvelopeParams {
                expected_profile: StrategyProfile::DeepWick1803xLev,
                hmac_secret: "wrong-secret",
                now_utc: now,
                authenticated_account_id: Some("226708813"),
                nav_usd: Some(99.41),
                allow_nav_above_cap_for_reduce_only: false,
                spec: None,
            },
        )
        .is_err());

        // Below min_nav ($60) fails closed for entries, allowed for reduce-only
        assert!(verify_envelope(
            &env,
            &VerifyEnvelopeParams {
                expected_profile: StrategyProfile::DeepWick1803xLev,
                hmac_secret: TEST_HMAC,
                now_utc: now,
                authenticated_account_id: Some("226708813"),
                nav_usd: Some(55.0),
                allow_nav_above_cap_for_reduce_only: false,
                spec: None,
            },
        )
        .is_err());
        verify_envelope(
            &env,
            &VerifyEnvelopeParams {
                expected_profile: StrategyProfile::DeepWick1803xLev,
                hmac_secret: TEST_HMAC,
                now_utc: now,
                authenticated_account_id: Some("226708813"),
                nav_usd: Some(55.0),
                allow_nav_above_cap_for_reduce_only: true,
                spec: None,
            },
        )
        .unwrap();

        // Expired envelope fails closed
        assert!(verify_envelope(
            &env,
            &VerifyEnvelopeParams {
                expected_profile: StrategyProfile::DeepWick1803xLev,
                hmac_secret: TEST_HMAC,
                now_utc: now + Duration::days(31),
                authenticated_account_id: Some("226708813"),
                nav_usd: Some(99.41),
                allow_nav_above_cap_for_reduce_only: true,
                spec: None,
            },
        )
        .is_err());
    }
}
