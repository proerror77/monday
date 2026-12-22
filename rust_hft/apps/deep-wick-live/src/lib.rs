#![forbid(unsafe_code)]

pub mod bybit_v5;
pub mod envelope;
pub mod gbdt_runtime;
pub mod runner;
pub mod spec;
pub mod storage;
pub mod strategy;
pub mod ws_client;

use chrono::{DateTime, Utc};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DeepWickError {
    #[error("{0}")]
    Envelope(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Runtime(String),
}

pub type DwResult<T> = Result<T, DeepWickError>;

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;

    fn now_utc(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.now_ms()).unwrap_or(DateTime::UNIX_EPOCH)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "Wall-clock system boundary for live runtime timestamps and Bybit V5 request signing"
    )]
    fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis()
    }
}

pub fn round_n(val: f64, decimals: i32) -> f64 {
    if !val.is_finite() {
        return 0.0;
    }
    let scale = 10_f64.powi(decimals);
    let rounded = (val * scale).round() / scale;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

pub fn utc_day_str(ts_ms: i64) -> String {
    let dt = DateTime::from_timestamp_millis(ts_ms).unwrap_or(DateTime::UNIX_EPOCH);
    dt.format("%Y-%m-%d").to_string()
}

pub fn utc_iso_str(ts_ms: i64) -> String {
    let dt = DateTime::from_timestamp_millis(ts_ms).unwrap_or(DateTime::UNIX_EPOCH);
    dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn random_hex(num_bytes: usize) -> DwResult<String> {
    let mut buf = vec![0_u8; num_bytes];
    getrandom::getrandom(&mut buf)
        .map_err(|err| DeepWickError::Runtime(format!("CSPRNG getrandom failed: {err}")))?;
    Ok(hex::encode(buf))
}
