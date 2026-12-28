//! Verify the detached research permit before accessing the tape.
//! The independent reviewer binds one frozen replication and audit to these exact bytes.

use std::path::Path;

use ed25519_dalek::{Signature, VerifyingKey};
use hft_core::{Clock, SystemClock};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{tape, Request, Result};

pub(super) const REQUEST_SCHEMA: &str = "monday.cex_replay.forward_request.v1";
const PERMIT_SCHEMA: &str = "monday.cex_replay.forward_permit.v1";
// 2027-01-02 00:00 UTC. Leave 24 hours after the December protected windows.
const FIRST_FORWARD_US: u64 = 1_798_848_000_000_000;

pub(super) fn valid_window(request: &Request) -> bool {
    request.from_us >= FIRST_FORWARD_US
        && request.from_us.is_multiple_of(1000)
        && request.to_us.is_multiple_of(1000)
        && request.latency_ms <= 30_000
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Permit {
    schema: String,
    request_sha256: String,
    engine_sha256: String,
    replication_digest: String,
    audit_digest: String,
    signature_hex: String,
}

fn lower_hex<const N: usize>(text: &str) -> Result<[u8; N]> {
    if text.len() != 2 * N || text.bytes().any(|c| c.is_ascii_uppercase()) {
        return Err("invalid lowercase hex field".into());
    }
    let mut bytes = [0; N];
    hex::decode_to_slice(text, &mut bytes)?;
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn running_engine_sha256() -> Result<String> {
    // Follow the kernel's running image even if the original path has been replaced.
    let mut file = std::fs::File::open("/proc/self/exe")?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    Ok(hex::encode(hash.finalize()))
}

#[cfg(not(target_os = "linux"))]
fn running_engine_sha256() -> Result<String> {
    Err("forward replay requires Linux /proc/self/exe".into())
}

pub(super) struct Authority<'a> {
    key_hex: Option<&'a str>,
    now_us: u64,
    engine_sha256: fn() -> Result<String>,
}

impl<'a> Authority<'a> {
    pub(super) fn host() -> Self {
        Self {
            key_hex: option_env!("MONDAY_CEX_FORWARD_PUBLIC_KEY_HEX"),
            now_us: SystemClock.now_micros(),
            engine_sha256: running_engine_sha256,
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(key_hex: Option<&'a str>, clock: hft_core::FixedClock) -> Self {
        Self {
            key_hex,
            now_us: clock.now_micros(),
            engine_sha256: running_engine_sha256,
        }
    }

    #[cfg(test)]
    pub(super) fn with_fixture_engine(mut self) -> Self {
        self.engine_sha256 = || Ok("2".repeat(64));
        self
    }

    pub(super) fn verify(&self, path: &Path, request_sha256: &str, to_us: u64) -> Result<String> {
        if to_us > self.now_us {
            return Err("forward window has not closed".into());
        }
        let pin = self
            .key_hex
            .ok_or("forward verifier key missing at build")?;
        let key = VerifyingKey::from_bytes(&lower_hex(pin)?)?;
        let bytes = tape::read(path, 4096)?;
        // Serde also accepts positional arrays for structs. Only accept a named object.
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err("expected a forward permit object".into());
        }
        let p: Permit = serde_json::from_slice(&bytes).map_err(|_| "malformed forward permit")?;
        if p.schema != PERMIT_SCHEMA || p.request_sha256 != request_sha256 {
            return Err("forward permit request mismatch".into());
        }
        lower_hex::<32>(&p.engine_sha256)?;
        lower_hex::<32>(&p.replication_digest)?;
        lower_hex::<32>(&p.audit_digest)?;
        let signature = Signature::from_bytes(&lower_hex(&p.signature_hex)?);
        let message = format!(
            "{PERMIT_SCHEMA}\n{}\n{}\n{}\n{}\n",
            p.request_sha256, p.engine_sha256, p.replication_digest, p.audit_digest
        );
        key.verify_strict(message.as_bytes(), &signature)
            .map_err(|_| "invalid forward permit signature")?;
        if p.engine_sha256 != (self.engine_sha256)()? {
            return Err("forward permit engine mismatch".into());
        }
        Ok(hex::encode(Sha256::digest(bytes)))
    }
}
