//! Pure frozen model inference math, decision policies, and fixed runtime strategy specs.
//!
//! Separated from `hft-research-manifest` so live trading runtimes and strategies never compile
//! research-campaign or historical-replay schemas.

#![cfg_attr(not(test), forbid(unsafe_code))]
#![deny(unsafe_code)]

pub mod batch;
pub mod gbdt;
pub mod micro_transformer;
pub mod mlp_training;
pub mod model;
pub mod prediction_probability;
pub mod xs_policy;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest id cannot be empty")]
    EmptyId,
    #[error("manifest reference kind cannot be empty")]
    EmptyKind,
    #[error("CEX replay snapshot identity is invalid: {0}")]
    InvalidCexReplaySnapshot(&'static str),
    #[error("CEX replay dataset identity is invalid: {0}")]
    InvalidCexReplayDataset(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ManifestId(String);

impl ManifestId {
    pub fn new(value: impl Into<String>) -> Result<Self, ManifestError> {
        let value = value.into();
        let id = Self(value);
        id.validate()?;
        Ok(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.0.trim().is_empty() {
            return Err(ManifestError::EmptyId);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub uri: String,
    pub content_type: String,
    pub checksum: Option<String>,
}

pub fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value == value.to_ascii_lowercase()
}
