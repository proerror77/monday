//! Redaction, secret assertion, and credential-free URL validation for the Foundry seam.

use crate::SeamError;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use url::Url;

pub(crate) const REDACTED: &str = "[REDACTED]";

fn forbidden_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)^(api[_-]?key|api[_-]?secret|access[_-]?key[_-]?(?:id|secret)?|",
            r"security[_-]?token|secret|password|passwd|token|access[_-]?token|",
            r"refresh[_-]?token|private[_-]?key|passphrase|ssh[_-]?key|",
            r"credentials?|auth[_-]?header|cookie|session[_-]?secret)$"
        ))
        .expect("valid forbidden field regex")
    })
}

fn secret_patterns() -> &'static [(&'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                "private key block",
                Regex::new(
                    r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                )
                .expect("valid PEM block regex"),
            ),
            (
                "private key header",
                Regex::new(
                    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[ \t]*[A-Za-z0-9+/=]{16,})?",
                )
                .expect("valid PEM header regex"),
            ),
            (
                "SSH key",
                Regex::new(concat!(
                    r"\b(?:ssh-(?:rsa|ed25519|dss)|ecdsa-sha2-nistp(?:256|384|521)|",
                    r"sk-ssh-[a-z0-9-]+(?:@openssh\.com)?|",
                    r"sk-ecdsa-sha2-nistp(?:256|384|521)(?:@openssh\.com)?)\s+[A-Za-z0-9+/=]{16,}"
                ))
                .expect("valid SSH key regex"),
            ),
            (
                "bearer token",
                Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}")
                    .expect("valid bearer regex"),
            ),
            (
                "credentialed URI",
                Regex::new(r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@]*:[^/\s@]+@")
                    .expect("valid credentialed URI regex"),
            ),
            (
                "API key",
                Regex::new(r"\bsk-[A-Za-z0-9_-]{12,}").expect("valid sk- regex"),
            ),
            (
                "GitHub PAT",
                Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}").expect("valid github_pat regex"),
            ),
            (
                "GitHub token",
                Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{12,}").expect("valid gh token regex"),
            ),
            (
                "GitLab token",
                Regex::new(r"\bglpat-[A-Za-z0-9_-]{12,}").expect("valid glpat regex"),
            ),
            (
                "Google OAuth token",
                Regex::new(r"\bya29\.[A-Za-z0-9._-]+").expect("valid ya29 regex"),
            ),
            (
                "Google API key",
                Regex::new(r"\bAIza[0-9A-Za-z_-]{20,}").expect("valid AIza regex"),
            ),
            (
                "AWS access key",
                Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("valid AKIA regex"),
            ),
            (
                "Aliyun AccessKeyId",
                Regex::new(r"\bLTAI[0-9A-Za-z]{12,24}\b").expect("valid LTAI regex"),
            ),
            (
                "Slack token",
                Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]+").expect("valid slack regex"),
            ),
            (
                "email address",
                Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b")
                    .expect("valid email regex"),
            ),
        ]
    })
}

fn private_ipv4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?:^|[^0-9.])(",
            r"10(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}|",
            r"172\.(?:1[6-9]|2\d|3[01])(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){2}|",
            r"192\.168(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){2}|",
            r"127(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}|",
            r"169\.254(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){2}",
            r")(?:[^0-9.]|$)"
        ))
        .expect("valid private ipv4 regex")
    })
}

fn any_ipv4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[^0-9.])((?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3})(?:[^0-9.]|$)",
        )
        .expect("valid ipv4 regex")
    })
}

fn any_ipv6_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:^|[^0-9A-Fa-f:])(",
            r"(?:[0-9A-Fa-f]{1,4}:){7}[0-9A-Fa-f]{1,4}|",
            r"(?:[0-9A-Fa-f]{1,4}:){1,7}:(?:[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4}){0,5})?|",
            r"::(?:ffff:(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}|",
            r"[0-9A-Fa-f]{1,4}:[0-9A-Fa-f]{1,4})|[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4}){0,6})",
            r")(?:[^0-9A-Fa-f:]|$)"
        ))
        .expect("valid ipv6 regex")
    })
}

fn replace_bounded_group(input: &str, re: &Regex) -> String {
    let mut current = input.to_string();
    loop {
        let Some(captures) = re.captures(&current) else {
            return current;
        };
        let Some(group) = captures.get(1) else {
            return current;
        };
        let mut next = String::with_capacity(current.len());
        next.push_str(&current[..group.start()]);
        next.push_str(REDACTED);
        next.push_str(&current[group.end()..]);
        current = next;
    }
}

/// Redacts credentials, tokens, private keys, SSH keys, private/loopback IPv4, emails,
/// and credential-bearing URIs from text.
pub fn redact_text(input: &str) -> String {
    let mut out = input.to_string();
    for (_, re) in secret_patterns() {
        out = re.replace_all(&out, REDACTED).into_owned();
    }
    replace_bounded_group(&out, private_ipv4_re())
}

/// Redacts all secrets/PII plus all public and private IPv4 and IPv6 addresses.
pub fn redact_all_ips(input: &str) -> String {
    let stage1 = redact_text(input);
    let stage2 = replace_bounded_group(&stage1, any_ipv6_re());
    replace_bounded_group(&stage2, any_ipv4_re())
}

/// Returns `true` if `key` names a forbidden secret/credential field.
pub fn is_forbidden_field(key: &str) -> bool {
    forbidden_field_re().is_match(key)
}

/// Recursively strips forbidden secret keys, omits null/empty strings and empty arrays
/// (preserving required classification arrays), and redacts sensitive text in keys and values.
pub fn sanitize_json_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text(text)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_json_value).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            let mut next_suffix = BTreeMap::new();
            for (key, val) in map {
                if is_forbidden_field(key) {
                    continue;
                }
                if val.is_null() {
                    continue;
                }
                if let Value::String(s) = val {
                    if s.is_empty() {
                        continue;
                    }
                }
                let cleaned = sanitize_json_value(val);
                if let Value::Array(ref arr) = cleaned {
                    if arr.is_empty() && !matches!(key.as_str(), "markings" | "compartments") {
                        continue;
                    }
                }
                // Reserve literal names, including suffixes, even before visiting them.
                let mut name = redact_text(key);
                if name != *key && (map.contains_key(&name) || out.contains_key(&name)) {
                    let next = next_suffix.entry(name.clone()).or_insert(2_usize);
                    loop {
                        let candidate = format!("{name}#{next}");
                        *next += 1;
                        if !map.contains_key(&candidate) && !out.contains_key(&candidate) {
                            name = candidate;
                            break;
                        }
                    }
                }
                out.insert(name, cleaned);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Verifies that a serialized JSON value contains zero unredacted secret/PII patterns.
pub fn assert_no_secrets(value: &Value, label: &str) -> Result<(), SeamError> {
    let serialized = serde_json::to_string(value)?;
    assert_no_secrets_str(&serialized, label)
}

/// Verifies that raw text contains zero unredacted secret/PII patterns.
pub fn assert_no_secrets_str(serialized: &str, label: &str) -> Result<(), SeamError> {
    for (name, re) in secret_patterns() {
        if re.is_match(serialized) {
            return Err(SeamError::RedactionViolation(format!(
                "detected {name} in {label}"
            )));
        }
    }
    if private_ipv4_re().is_match(serialized) {
        return Err(SeamError::RedactionViolation(format!(
            "detected private IPv4 address in {label}"
        )));
    }
    Ok(())
}

/// Validates a Foundry HTTP base URL, rejecting non-http(s) schemes and embedded credentials.
pub fn validate_foundry_url(raw: &str) -> Result<Url, SeamError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SeamError::Validation(
            "Foundry URL must be a non-empty http(s) URL".to_string(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|error| {
        SeamError::Validation(format!(
            "invalid Foundry URL {}: {error}",
            redact_text(trimmed)
        ))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(SeamError::Validation(format!(
            "unsupported Foundry URL scheme: {}",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SeamError::Validation(
            "Foundry URL must not embed credentials; pass --token-file or FOUNDRY_TOKEN"
                .to_string(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(SeamError::Validation(
            "Foundry URL must include a host".to_string(),
        ));
    }
    Ok(parsed)
}

/// Returns `true` when `url` targets loopback (`127.0.0.1`, `::1`, or `localhost`).
pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_json_value;
    use hft_fs_safety::sha256_bytes;
    use serde_json::json;

    #[test]
    fn colliding_redacted_keys_preserve_both_values_and_affect_the_digest() {
        let sanitize =
            |status: &str| sanitize_json_value(&json!({"10.0.0.1":status,"10.0.0.2":"healthy"}));
        let timeout = sanitize("timeout");
        let refused = sanitize("refused");
        assert_eq!(
            timeout,
            json!({"[REDACTED]":"timeout","[REDACTED]#2":"healthy"})
        );
        assert_eq!(
            refused,
            json!({"[REDACTED]":"refused","[REDACTED]#2":"healthy"})
        );
        assert_ne!(
            sha256_bytes(&serde_json::to_vec(&timeout).unwrap()),
            sha256_bytes(&serde_json::to_vec(&refused).unwrap())
        );
    }

    #[test]
    fn colliding_redacted_keys_reserve_literal_names_and_suffixes_per_object() {
        let input = json!({
            "10.0.0.1":"timeout", "10.0.0.2":"healthy",
            "[REDACTED]":"literal", "[REDACTED]#2":"reserved",
            "nested":{"10.0.0.1":"offline"}
        });
        assert_eq!(
            sanitize_json_value(&input),
            json!({
                "[REDACTED]":"literal", "[REDACTED]#2":"reserved",
                "[REDACTED]#3":"timeout", "[REDACTED]#4":"healthy",
                "nested":{"[REDACTED]":"offline"}
            })
        );
    }
}
