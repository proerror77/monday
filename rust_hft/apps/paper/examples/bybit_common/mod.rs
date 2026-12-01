//! Shared READ-ONLY Bybit V5 helpers for the paper examples.
//!
//! Safety by construction:
//! - Only `GET` exists here (no POST/DELETE method is reachable), and the path is checked against an
//!   allow-list of read endpoints, so order / cancel / transfer / withdraw endpoints cannot be called.
//! - Secrets are never formatted into errors, logs or reports. `mask_key` is the only way an API key
//!   is ever rendered (`first4...last4`).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use integration::signing::{BybitCredentials, BybitSigner};
use serde_json::Value;

pub const ENV_LOCAL_PATH: &str = "/Users/proerror/Documents/monday/.env.local";

/// Read-only endpoint allow-list (path prefixes).
const READ_ONLY_PATH_ALLOWLIST: &[&str] = &[
    "/v5/user/query-api",
    "/v5/account/wallet-balance",
    "/v5/account/fee-rate",
    "/v5/position/list",
    "/v5/market/",
];

/// Parse `KEY=VALUE` lines (comments, blank lines and `export ` prefixes tolerated).
pub fn load_env_file(path: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        out.insert(k.trim().to_string(), v.to_string());
    }
    out
}

/// Look up `key` in the env file first, then in the process environment.
pub fn env_get(file: &BTreeMap<String, String>, key: &str) -> Option<String> {
    file.get(key)
        .cloned()
        .or_else(|| std::env::var(key).ok())
        .filter(|v| !v.is_empty())
}

/// `first4...last4`; short keys are fully hidden.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

pub fn pf(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

pub struct ReadOnlyBybit {
    http: reqwest::Client,
    base_url: String,
    signer: BybitSigner,
    api_key_masked: String,
}

impl ReadOnlyBybit {
    /// Build from env (file first). Returns `None` when key or secret is missing.
    pub fn from_env(file: &BTreeMap<String, String>) -> Option<Self> {
        let key = env_get(file, "BYBIT_API_KEY")?;
        let secret = env_get(file, "BYBIT_API_SECRET").or_else(|| env_get(file, "BYBIT_SECRET"))?;
        let base_url = env_get(file, "BYBIT_REST_URL")
            .unwrap_or_else(|| "https://api.bybit.com".to_string())
            .trim_end_matches('/')
            .to_string();
        let api_key_masked = mask_key(&key);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .ok()?;
        Some(Self {
            http,
            base_url,
            signer: BybitSigner::new(BybitCredentials::new(key, secret)),
            api_key_masked,
        })
    }

    pub fn api_key_masked(&self) -> &str {
        &self.api_key_masked
    }

    /// Signed read-only `GET`. Errors never contain credentials or headers.
    pub async fn get(&self, path: &str, query: &str) -> Result<Value, String> {
        if !READ_ONLY_PATH_ALLOWLIST.iter().any(|p| path.starts_with(p)) {
            return Err(format!("path `{path}` is not on the read-only allow-list"));
        }
        let headers = self.signer.generate_headers("GET", path, query, None);
        let url = if query.is_empty() {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}{}?{}", self.base_url, path, query)
        };
        let mut req = self.http.get(&url);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("GET {path}: transport error: {}", e.without_url()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("GET {path}: body error: {}", e.without_url()))?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|_| format!("GET {path}: HTTP {status}: non-JSON response"))?;
        let ret_code = v.get("retCode").and_then(|c| c.as_i64()).unwrap_or(-1);
        if !status.is_success() || ret_code != 0 {
            let msg = v.get("retMsg").and_then(|m| m.as_str()).unwrap_or("?");
            return Err(format!("GET {path}: HTTP {status} retCode={ret_code} retMsg={msg}"));
        }
        Ok(v)
    }
}
