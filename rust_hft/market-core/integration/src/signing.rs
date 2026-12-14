//! 多交易所 API 签名实现
use base64::prelude::*;
use ed25519_dalek::{Signer as _, SigningKey};
use hft_core::{HftError, HftResult};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::HashMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug)]
pub struct BitgetCredentials {
    pub api_key: String,
    pub secret_key: String,
    pub passphrase: String,
}

impl BitgetCredentials {
    pub fn new(api_key: String, secret_key: String, passphrase: String) -> Self {
        Self {
            api_key,
            secret_key,
            passphrase,
        }
    }
}

/// Bitget API 簽名生成器
pub struct BitgetSigner {
    credentials: BitgetCredentials,
}

impl BitgetSigner {
    pub fn new(credentials: BitgetCredentials) -> Self {
        Self { credentials }
    }

    /// 生成當前時間戳（毫秒）
    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP request signing requires current wall-clock timestamp"
    )]
    pub fn current_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64
    }

    /// 生成簽名標頭
    pub fn generate_headers(
        &self,
        method: &str,
        request_path: &str,
        body: &str,
        timestamp: Option<u64>,
    ) -> HashMap<String, String> {
        let timestamp = timestamp.unwrap_or_else(Self::current_timestamp);

        // 生成簽名字符串：timestamp + method + requestPath + body
        let sign_string = format!("{}{}{}{}", timestamp, method, request_path, body);

        // HMAC-SHA256 簽名
        let signature = self.sign_hmac_sha256(&sign_string);

        let mut headers = HashMap::new();
        headers.insert("ACCESS-KEY".to_string(), self.credentials.api_key.clone());
        headers.insert("ACCESS-SIGN".to_string(), signature);
        headers.insert("ACCESS-TIMESTAMP".to_string(), timestamp.to_string());
        headers.insert(
            "ACCESS-PASSPHRASE".to_string(),
            self.credentials.passphrase.clone(),
        );
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        headers
    }

    /// HMAC-SHA256 簽名
    fn sign_hmac_sha256(&self, message: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(self.credentials.secret_key.as_bytes())
            .expect("HMAC can take key of any size");

        mac.update(message.as_bytes());
        let result = mac.finalize();

        // 返回 base64 編碼的簽名
        BASE64_STANDARD.encode(result.into_bytes())
    }
}

// 向後兼容的通用簽名函數
pub fn sign_request(secret: &str, payload: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC can take key of any size");

    mac.update(payload.as_bytes());
    let result = mac.finalize();

    BASE64_STANDARD.encode(result.into_bytes())
}

///// BINANCE API 签名 /////

#[derive(Clone, Debug)]
pub struct BinanceCredentials {
    pub api_key: String,
    pub secret_key: String,
}

impl BinanceCredentials {
    pub fn new(api_key: String, secret_key: String) -> Self {
        Self {
            api_key,
            secret_key,
        }
    }
}

#[derive(Clone)]
enum BinanceSigningKey {
    Hmac(String),
    Ed25519(SigningKey),
}

/// Stack-allocated signature buffer for zero-allocation Binance WS API requests:
/// 64 lowercase hex bytes for HMAC-SHA256 or 88 Base64 bytes for Ed25519.
#[derive(Clone, Copy)]
pub struct BinanceWsSignature {
    buf: [u8; 88],
    len: usize,
}

impl BinanceWsSignature {
    #[inline]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }
}

fn percent_encode_base64(b64: &str) -> String {
    let mut out = String::with_capacity(b64.len() + 12);
    for ch in b64.chars() {
        match ch {
            '+' => out.push_str("%2B"),
            '/' => out.push_str("%2F"),
            '=' => out.push_str("%3D"),
            other => out.push(other),
        }
    }
    out
}

/// Binance API 签名生成器（支持 HMAC-SHA256 与 Ed25519 REST/WS 签名）
#[derive(Clone)]
pub struct BinanceSigner {
    api_key: String,
    key: BinanceSigningKey,
}

impl BinanceSigner {
    pub fn new(credentials: BinanceCredentials) -> Self {
        Self {
            api_key: credentials.api_key,
            key: BinanceSigningKey::Hmac(credentials.secret_key),
        }
    }

    /// Creates a REST/WS `BinanceSigner` backed by an Ed25519 private key so REST reconciliation
    /// endpoints (`account`, `openOrders`, etc.) sign with RFC 8032 Ed25519 instead of HMAC.
    pub fn from_ed25519(signer: &BinanceEd25519Signer) -> Self {
        Self {
            api_key: signer.api_key.clone(),
            key: BinanceSigningKey::Ed25519(signer.signing_key.clone()),
        }
    }

    /// 生成当前时间戳（毫秒）
    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP request signing requires current wall-clock timestamp"
    )]
    pub fn current_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64
    }

    /// 生成签名（用于 REST 查询参数：HMAC 返回 64 字符十六进制，Ed25519 返回 URL 编码的 Base64）
    pub fn sign_query(&self, query: &str) -> String {
        match &self.key {
            BinanceSigningKey::Hmac(secret) => {
                let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
                    .expect("HMAC can take key of any size");
                mac.update(query.as_bytes());
                let result = mac.finalize();
                hex::encode(result.into_bytes())
            }
            BinanceSigningKey::Ed25519(signing_key) => {
                let sig = signing_key.sign(query.as_bytes());
                let b64 = BASE64_STANDARD.encode(sig.to_bytes());
                percent_encode_base64(&b64)
            }
        }
    }

    fn sign_ws_query(&self, query: &str) -> String {
        match &self.key {
            BinanceSigningKey::Hmac(_) => self.sign_query(query),
            BinanceSigningKey::Ed25519(signing_key) => {
                let sig = signing_key.sign(query.as_bytes());
                BASE64_STANDARD.encode(sig.to_bytes())
            }
        }
    }

    /// 生成带签名的查询参数
    pub fn sign_request(&self, params: &mut HashMap<String, String>) -> String {
        // 添加时间戳
        params.insert(
            "timestamp".to_string(),
            Self::current_timestamp().to_string(),
        );

        // 构建查询字符串
        let mut query_pairs: Vec<_> = params.iter().collect();
        query_pairs.sort_by_key(|&(key, _)| key);
        let query = query_pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&");

        // 生成签名
        let signature = self.sign_query(&query);

        format!("{}&signature={}", query, signature)
    }

    /// Returns the configured Binance API key (public identifier).
    #[inline]
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Streams already alphabetically sorted `(key, value)` pairs directly into HMAC-SHA256
    /// (64 hex chars) or Ed25519 (88 raw Base64 chars) on the stack for WS API JSON payloads.
    pub fn sign_sorted_pairs(&self, sorted_pairs: &[(&str, &str)]) -> BinanceWsSignature {
        match &self.key {
            BinanceSigningKey::Hmac(secret) => {
                const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
                let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
                    .expect("HMAC can take key of any size");
                for (idx, (key, value)) in sorted_pairs.iter().enumerate() {
                    if idx > 0 {
                        mac.update(b"&");
                    }
                    mac.update(key.as_bytes());
                    mac.update(b"=");
                    mac.update(value.as_bytes());
                }
                let digest = mac.finalize().into_bytes();
                let mut buf = [0u8; 88];
                for (i, &byte) in digest.iter().enumerate() {
                    buf[i * 2] = HEX_LOWER[(byte >> 4) as usize];
                    buf[i * 2 + 1] = HEX_LOWER[(byte & 0x0f) as usize];
                }
                BinanceWsSignature { buf, len: 64 }
            }
            BinanceSigningKey::Ed25519(signing_key) => {
                let mut stack_payload = [0u8; 1024];
                let mut total_len = 0usize;
                for (idx, (k, v)) in sorted_pairs.iter().enumerate() {
                    total_len += usize::from(idx > 0) + k.len() + 1 + v.len();
                }
                let sig = if total_len <= stack_payload.len() {
                    let mut pos = 0usize;
                    for (idx, (k, v)) in sorted_pairs.iter().enumerate() {
                        if idx > 0 {
                            stack_payload[pos] = b'&';
                            pos += 1;
                        }
                        stack_payload[pos..pos + k.len()].copy_from_slice(k.as_bytes());
                        pos += k.len();
                        stack_payload[pos] = b'=';
                        pos += 1;
                        stack_payload[pos..pos + v.len()].copy_from_slice(v.as_bytes());
                        pos += v.len();
                    }
                    signing_key.sign(&stack_payload[..pos])
                } else {
                    let mut payload = Vec::with_capacity(total_len);
                    for (idx, (k, v)) in sorted_pairs.iter().enumerate() {
                        if idx > 0 {
                            payload.push(b'&');
                        }
                        payload.extend_from_slice(k.as_bytes());
                        payload.push(b'=');
                        payload.extend_from_slice(v.as_bytes());
                    }
                    signing_key.sign(&payload)
                };
                let mut buf = [0u8; 88];
                let len = BASE64_STANDARD
                    .encode_slice(sig.to_bytes(), &mut buf)
                    .expect("88-byte buffer holds Base64 of 64-byte Ed25519 signature");
                BinanceWsSignature { buf, len }
            }
        }
    }

    /// Add the authentication fields required by Binance Spot WebSocket API SIGNED requests.
    pub fn sign_ws_api_params(&self, params: &mut HashMap<String, String>) {
        params.insert("apiKey".to_string(), self.api_key.clone());
        params.insert(
            "timestamp".to_string(),
            Self::current_timestamp().to_string(),
        );
        let mut query_pairs: Vec<_> = params.iter().collect();
        query_pairs.sort_by_key(|(key, _)| *key);
        let query = query_pairs
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        params.insert("signature".to_string(), self.sign_ws_query(&query));
    }

    /// 生成请求头
    pub fn generate_headers(&self) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        headers.insert("X-MBX-APIKEY".to_string(), self.api_key.clone());
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers
    }
}

/// Ed25519 signer for Binance WebSocket API `session.logon` connection-level authentication
/// (`ws-api/v3` Spot and `ws-fapi/v1` USD-M). Once logged on, subsequent `order.place` and
/// `order.cancel` requests on the same connection omit per-order `apiKey` and `signature`.
#[derive(Clone)]
pub struct BinanceEd25519Signer {
    api_key: String,
    signing_key: SigningKey,
}

impl fmt::Debug for BinanceEd25519Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinanceEd25519Signer")
            .field("api_key_len", &self.api_key.len())
            .field("signing_key", &"<redacted>")
            .finish()
    }
}

impl BinanceEd25519Signer {
    /// RFC 8410 Ed25519 PKCS#8 DER prefix (16 bytes) preceding the 32-byte raw seed.
    const PKCS8_ED25519_PREFIX: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];

    pub fn from_seed_bytes(api_key: String, seed: [u8; 32]) -> HftResult<Self> {
        if api_key.trim().is_empty() {
            return Err(HftError::Config(
                "Binance Ed25519 session signer requires a non-empty api_key".to_string(),
            ));
        }
        Ok(Self {
            api_key,
            signing_key: SigningKey::from_bytes(&seed),
        })
    }

    /// Parses an Ed25519 private key from PKCS#8 PEM (`-----BEGIN PRIVATE KEY-----`),
    /// 64-character hex seed, or Base64-encoded 32-byte seed / 48-byte PKCS#8 DER.
    pub fn from_private_key_str(api_key: String, raw_key: &str) -> HftResult<Self> {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            return Err(HftError::Config(
                "Binance Ed25519 private key cannot be empty".to_string(),
            ));
        }
        let seed = if trimmed.contains("-----BEGIN") {
            let body: String = trimmed
                .lines()
                .map(str::trim)
                .filter(|line| !line.starts_with("-----") && !line.is_empty())
                .collect();
            let der = BASE64_STANDARD.decode(body.as_bytes()).map_err(|e| {
                HftError::Config(format!("invalid Binance Ed25519 PEM base64: {e}"))
            })?;
            Self::extract_seed_from_pkcs8_der(&der)?
        } else if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let decoded = hex::decode(trimmed)
                .map_err(|e| HftError::Config(format!("invalid Binance Ed25519 hex seed: {e}")))?;
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&decoded);
            seed
        } else {
            let decoded = BASE64_STANDARD.decode(trimmed.as_bytes()).map_err(|e| {
                HftError::Config(format!(
                    "Binance Ed25519 private key must be PKCS#8 PEM, 64-char hex, or Base64: {e}"
                ))
            })?;
            if decoded.len() == 32 {
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&decoded);
                seed
            } else {
                Self::extract_seed_from_pkcs8_der(&decoded)?
            }
        };
        Self::from_seed_bytes(api_key, seed)
    }

    fn extract_seed_from_pkcs8_der(der: &[u8]) -> HftResult<[u8; 32]> {
        if der.len() == 48 && der[..16] == Self::PKCS8_ED25519_PREFIX {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&der[16..48]);
            return Ok(seed);
        }
        Err(HftError::Config(format!(
            "unsupported Binance Ed25519 PKCS#8 DER format (len={})",
            der.len()
        )))
    }

    #[inline]
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn sign_base64(&self, payload: &[u8]) -> String {
        let sig = self.signing_key.sign(payload);
        BASE64_STANDARD.encode(sig.to_bytes())
    }

    /// Builds a Binance WS API `session.logon` JSON frame signing `apiKey=<key>&timestamp=<ts>`.
    pub fn build_session_logon_json(&self, request_id: &str, timestamp_ms: u64) -> String {
        let payload = format!("apiKey={}&timestamp={timestamp_ms}", self.api_key);
        let signature = self.sign_base64(payload.as_bytes());
        serde_json::json!({
            "id": request_id,
            "method": "session.logon",
            "params": {
                "apiKey": self.api_key,
                "timestamp": timestamp_ms,
                "signature": signature,
            }
        })
        .to_string()
    }
}

///// BYBIT API 签名 /////

#[derive(Clone, Debug)]
pub struct BybitCredentials {
    pub api_key: String,
    pub secret_key: String,
}

impl BybitCredentials {
    pub fn new(api_key: String, secret_key: String) -> Self {
        Self {
            api_key,
            secret_key,
        }
    }
}

/// Bybit API 签名生成器
#[derive(Clone)]
pub struct BybitSigner {
    credentials: BybitCredentials,
}

impl BybitSigner {
    pub fn new(credentials: BybitCredentials) -> Self {
        Self { credentials }
    }

    /// 生成当前时间戳（毫秒）
    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP request signing requires current wall-clock timestamp"
    )]
    pub fn current_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64
    }

    /// 生成签名 (v5 API)
    pub fn generate_headers(
        &self,
        _method: &str,
        _request_path: &str,
        params: &str,
        timestamp: Option<u64>,
    ) -> HashMap<String, String> {
        let timestamp = timestamp.unwrap_or_else(Self::current_timestamp);
        let recv_window = "5000"; // 5s 接收窗口

        // 生成签名字符串：timestamp + apiKey + recvWindow + params
        let sign_string = format!(
            "{}{}{}{}",
            timestamp, self.credentials.api_key, recv_window, params
        );

        // HMAC-SHA256 签名
        let signature = self.sign_hmac_sha256(&sign_string);

        let mut headers = HashMap::new();
        headers.insert(
            "X-BAPI-API-KEY".to_string(),
            self.credentials.api_key.clone(),
        );
        headers.insert("X-BAPI-SIGN".to_string(), signature);
        headers.insert("X-BAPI-TIMESTAMP".to_string(), timestamp.to_string());
        headers.insert("X-BAPI-RECV-WINDOW".to_string(), recv_window.to_string());
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        headers
    }

    /// HMAC-SHA256 签名
    fn sign_hmac_sha256(&self, message: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(self.credentials.secret_key.as_bytes())
            .expect("HMAC can take key of any size");

        mac.update(message.as_bytes());
        let result = mac.finalize();

        hex::encode(result.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bitget_signing() {
        let credentials = BitgetCredentials::new(
            "test_key".to_string(),
            "test_secret".to_string(),
            "test_passphrase".to_string(),
        );

        let signer = BitgetSigner::new(credentials);
        let headers = signer.generate_headers(
            "GET",
            "/api/v2/spot/account/assets",
            "",
            Some(1640995200000),
        );

        assert!(headers.contains_key("ACCESS-KEY"));
        assert!(headers.contains_key("ACCESS-SIGN"));
        assert!(headers.contains_key("ACCESS-TIMESTAMP"));
        assert!(headers.contains_key("ACCESS-PASSPHRASE"));
    }

    #[test]
    fn test_binance_signing() {
        let credentials =
            BinanceCredentials::new("test_key".to_string(), "test_secret".to_string());

        let signer = BinanceSigner::new(credentials);
        let mut params = HashMap::new();
        params.insert("symbol".to_string(), "BTCUSDT".to_string());

        let query = signer.sign_request(&mut params);
        assert!(query.contains("signature="));
        assert!(query.contains("timestamp="));
    }

    #[test]
    fn binance_ws_api_params_include_stable_auth_fields() {
        let signer = BinanceSigner::new(BinanceCredentials::new(
            "test_key".to_string(),
            "test_secret".to_string(),
        ));
        let mut params = HashMap::from([("symbol".to_string(), "BTCUSDT".to_string())]);

        signer.sign_ws_api_params(&mut params);

        assert_eq!(params.get("apiKey").map(String::as_str), Some("test_key"));
        assert!(params.contains_key("timestamp"));
        assert_eq!(params.get("signature").map(String::len), Some(64));
    }

    #[test]
    fn binance_streaming_sorted_hmac_matches_sign_query_exactly() {
        let signer = BinanceSigner::new(BinanceCredentials::new(
            "my-key".to_string(),
            "my-secret".to_string(),
        ));
        let pairs = [
            ("apiKey", "my-key"),
            ("newClientOrderId", "cid-1"),
            ("quantity", "0.5"),
            ("recvWindow", "5000"),
            ("side", "BUY"),
            ("symbol", "BTCUSDT"),
            ("timestamp", "1700000000000"),
            ("type", "MARKET"),
        ];
        let streamed = signer.sign_sorted_pairs(&pairs);
        let expected = signer.sign_query(
            "apiKey=my-key&newClientOrderId=cid-1&quantity=0.5&recvWindow=5000&side=BUY&symbol=BTCUSDT&timestamp=1700000000000&type=MARKET",
        );
        assert_eq!(streamed.as_str(), expected);
    }

    #[test]
    fn binance_signer_from_ed25519_signs_rest_query_and_ws_params() {
        use ed25519_dalek::Signature;

        let seed = [19u8; 32];
        let ed = BinanceEd25519Signer::from_seed_bytes("ed-rest-key".into(), seed).unwrap();
        let signer = BinanceSigner::from_ed25519(&ed);
        let vk = SigningKey::from_bytes(&seed).verifying_key();

        assert_eq!(signer.api_key(), "ed-rest-key");
        assert_eq!(
            signer
                .generate_headers()
                .get("X-MBX-APIKEY")
                .map(String::as_str),
            Some("ed-rest-key")
        );

        let mut params = HashMap::from([("symbol".to_string(), "BTCUSDT".to_string())]);
        let signed = signer.sign_request(&mut params);
        let (query_prefix, encoded_sig) = signed
            .split_once("&signature=")
            .expect("signed REST query must include &signature=");
        assert!(!encoded_sig.contains('+'));
        assert!(!encoded_sig.contains('/'));
        assert!(!encoded_sig.contains('='));
        let raw_b64 = encoded_sig
            .replace("%2B", "+")
            .replace("%2F", "/")
            .replace("%3D", "=");
        let sig_bytes = BASE64_STANDARD.decode(&raw_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        vk.verify_strict(query_prefix.as_bytes(), &sig).unwrap();

        let pairs = [
            ("apiKey", "ed-rest-key"),
            ("symbol", "BTCUSDT"),
            ("timestamp", "1700000000000"),
        ];
        let ws_sig = signer.sign_sorted_pairs(&pairs);
        let ws_sig_bytes = BASE64_STANDARD.decode(ws_sig.as_str()).unwrap();
        let ws_sig_parsed = Signature::from_slice(&ws_sig_bytes).unwrap();
        vk.verify_strict(
            b"apiKey=ed-rest-key&symbol=BTCUSDT&timestamp=1700000000000",
            &ws_sig_parsed,
        )
        .unwrap();
    }

    #[test]
    fn binance_ed25519_session_logon_parses_pem_hex_base64_and_verifies_signature() {
        use ed25519_dalek::Signature;

        let seed = [7u8; 32];
        let hex_seed = hex::encode(seed);
        let b64_seed = BASE64_STANDARD.encode(seed);
        let mut pkcs8_der = Vec::with_capacity(48);
        pkcs8_der.extend_from_slice(&BinanceEd25519Signer::PKCS8_ED25519_PREFIX);
        pkcs8_der.extend_from_slice(&seed);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            BASE64_STANDARD.encode(&pkcs8_der)
        );

        let s_hex = BinanceEd25519Signer::from_private_key_str("ed-key".into(), &hex_seed).unwrap();
        let s_b64 = BinanceEd25519Signer::from_private_key_str("ed-key".into(), &b64_seed).unwrap();
        let s_pem = BinanceEd25519Signer::from_private_key_str("ed-key".into(), &pem).unwrap();

        let debug_str = format!("{s_pem:?}");
        assert!(debug_str.contains("<redacted>"));
        assert!(!debug_str.contains(&hex_seed));

        let ts = 1_770_736_694_138_u64;
        let frame_hex = s_hex.build_session_logon_json("logon-1", ts);
        let frame_b64 = s_b64.build_session_logon_json("logon-1", ts);
        let frame_pem = s_pem.build_session_logon_json("logon-1", ts);
        assert_eq!(frame_hex, frame_b64);
        assert_eq!(frame_hex, frame_pem);

        let parsed: serde_json::Value = serde_json::from_str(&frame_pem).unwrap();
        assert_eq!(parsed["id"], "logon-1");
        assert_eq!(parsed["method"], "session.logon");
        assert_eq!(parsed["params"]["apiKey"], "ed-key");
        assert_eq!(parsed["params"]["timestamp"].as_u64(), Some(ts));

        let sig_bytes = BASE64_STANDARD
            .decode(parsed["params"]["signature"].as_str().unwrap())
            .unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let vk = SigningKey::from_bytes(&seed).verifying_key();
        vk.verify_strict(format!("apiKey=ed-key&timestamp={ts}").as_bytes(), &sig)
            .unwrap();

        // Reject malformed keys fail-closed.
        assert!(BinanceEd25519Signer::from_private_key_str("".into(), &hex_seed).is_err());
        assert!(BinanceEd25519Signer::from_private_key_str("k".into(), "not-a-key!").is_err());
    }

    #[test]
    fn test_bybit_signing() {
        let credentials = BybitCredentials::new("test_key".to_string(), "test_secret".to_string());

        let signer = BybitSigner::new(credentials);
        let headers =
            signer.generate_headers("GET", "/v5/account/wallet-balance", "", Some(1640995200000));

        assert!(headers.contains_key("X-BAPI-API-KEY"));
        assert!(headers.contains_key("X-BAPI-SIGN"));
        assert!(headers.contains_key("X-BAPI-TIMESTAMP"));
        assert!(headers.contains_key("X-BAPI-RECV-WINDOW"));
    }
}
