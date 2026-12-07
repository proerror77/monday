//! TOML configuration loader and validator for the Polymarket market-tape recorder.
//!
//! Preserves exact compatibility with `deployment/aliyun/polymarket-market-tape.toml`
//! while failing closed on any non-recorder runtime configuration.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::tape::{LagPolicy, RecordingKind, RecordingLimits, RecordingPolicy};

const MAX_CONFIG_BYTES: u64 = 128 * 1024;
const DEFAULT_FEED_BROADCAST_CAPACITY: usize = 8_192;

/// Market data ingestion source boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketDataSource {
    #[default]
    LocalDb,
    ExternalDirect,
    Dual,
}

/// Top-level recorder TOML configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct RecorderConfig {
    pub runtime: RuntimeSection,
    pub strategy: StrategySection,
    #[serde(default)]
    pub reference_data: ReferenceDataSection,
    #[serde(default)]
    pub execution: ExecutionSection,
}

/// `[runtime]` section of `polymarket-market-tape.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeSection {
    #[serde(default = "default_mode")]
    pub mode: String,
    pub max_updates: Option<u64>,
    #[serde(default = "default_strategy_variant")]
    pub strategy_variant: String,
    #[serde(default = "default_prediction_family")]
    pub prediction_family: String,
    #[serde(default = "default_venue")]
    pub venue: String,
    #[serde(default)]
    pub market_data_source: MarketDataSource,
    pub record_market_updates_to: Option<PathBuf>,
    pub record_market_updates_max_records: Option<u64>,
    pub record_market_updates_max_bytes: Option<u64>,
    pub record_market_updates_rotate_on_limit: Option<bool>,
    pub record_market_updates_rotate_seconds: Option<u64>,
    #[serde(default)]
    pub record_market_updates_include_kinds: Vec<RecordingKind>,
    pub record_market_updates_quote_sample_ms: Option<u64>,
    pub record_market_updates_quote_depth_levels: Option<usize>,
    #[serde(default)]
    pub record_market_updates_event_scoped_quotes: bool,
    pub feed_broadcast_capacity: Option<usize>,
    #[serde(default)]
    pub feed_lag_policy: LagPolicy,
    pub skip_settlement_exits: Option<bool>,
}

/// `[strategy]` section carrying the crypto symbol universe.
#[derive(Debug, Clone, Deserialize)]
pub struct StrategySection {
    #[serde(default)]
    pub symbols: Vec<String>,
}

/// `[reference_data]` section carrying optional Pyth symbols and sports flag.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReferenceDataSection {
    #[serde(default)]
    pub pyth_symbols: Vec<String>,
    #[serde(default)]
    pub capture_sports_state: bool,
}

/// Optional `[execution]` compatibility section (ignored by pure recorder).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ExecutionSection {
    #[serde(default)]
    pub use_spread: bool,
    #[serde(default)]
    pub enable_partial_fills: bool,
    #[serde(default)]
    pub enable_market_impact: bool,
}

fn default_mode() -> String {
    "dryrun".to_owned()
}

fn default_strategy_variant() -> String {
    "noop".to_owned()
}

fn default_prediction_family() -> String {
    "crypto_expiry".to_owned()
}

fn default_venue() -> String {
    "polymarket".to_owned()
}

impl RecorderConfig {
    /// Load and parse a TOML configuration from disk using bounded regular-file IO.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = hft_fs_safety::read_bound_regular(path, MAX_CONFIG_BYTES)
            .with_context(|| format!("read recorder config {}", path.display()))?;
        let text = std::str::from_utf8(&bytes)
            .with_context(|| format!("decode recorder config {} as UTF-8", path.display()))?;
        Self::parse_toml(text)
    }

    /// Parse a TOML configuration string.
    pub fn parse_toml(input: &str) -> Result<Self> {
        toml::from_str(input).context("parse recorder TOML config")
    }

    /// Fail closed unless this config describes a pure dry-run public market-tape recorder.
    pub fn validate(&self, force_dry_run: bool) -> Result<()> {
        if !force_dry_run {
            bail!("polymarket-market-recorder requires --dry-run");
        }
        if !self.runtime.mode.eq_ignore_ascii_case("dryrun") {
            bail!(
                "unsupported runtime.mode {:?}; polymarket-market-recorder only supports \"dryrun\"",
                self.runtime.mode
            );
        }
        if !self.runtime.strategy_variant.eq_ignore_ascii_case("noop") {
            bail!(
                "unsupported runtime.strategy_variant {:?}; polymarket-market-recorder only supports \"noop\"",
                self.runtime.strategy_variant
            );
        }
        if !self
            .runtime
            .prediction_family
            .eq_ignore_ascii_case("crypto_expiry")
        {
            bail!(
                "unsupported runtime.prediction_family {:?}; expected \"crypto_expiry\"",
                self.runtime.prediction_family
            );
        }
        if !self.runtime.venue.eq_ignore_ascii_case("polymarket") {
            bail!(
                "unsupported runtime.venue {:?}; expected \"polymarket\"",
                self.runtime.venue
            );
        }
        if self.runtime.market_data_source != MarketDataSource::ExternalDirect {
            bail!(
                "unsupported runtime.market_data_source {:?}; polymarket-market-recorder requires \"external_direct\"",
                self.runtime.market_data_source
            );
        }
        if self.runtime.record_market_updates_to.is_none() {
            bail!("runtime.record_market_updates_to is required");
        }
        if self.reference_data.capture_sports_state {
            bail!("reference_data.capture_sports_state is not supported by polymarket-market-recorder");
        }
        self.validated_feed_broadcast_capacity()?;
        if self.normalized_symbols().is_empty() {
            bail!("strategy.symbols must contain at least one symbol");
        }
        Ok(())
    }

    #[must_use]
    pub fn record_market_updates_path(&self) -> Option<&Path> {
        self.runtime.record_market_updates_to.as_deref()
    }

    #[must_use]
    pub fn normalized_symbols(&self) -> Vec<String> {
        self.strategy
            .symbols
            .iter()
            .map(|symbol| symbol.trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect()
    }

    #[must_use]
    pub fn feed_broadcast_capacity(&self) -> usize {
        self.runtime
            .feed_broadcast_capacity
            .unwrap_or(DEFAULT_FEED_BROADCAST_CAPACITY)
    }

    pub fn validated_feed_broadcast_capacity(&self) -> Result<usize> {
        let capacity = self.feed_broadcast_capacity();
        if capacity == 0 {
            bail!("feed_broadcast_capacity must be greater than zero");
        }
        Ok(capacity)
    }

    #[must_use]
    pub fn feed_lag_policy(&self) -> LagPolicy {
        self.runtime.feed_lag_policy
    }

    #[must_use]
    pub fn recording_policy(&self) -> RecordingPolicy {
        RecordingPolicy {
            limits: RecordingLimits {
                max_records: self.runtime.record_market_updates_max_records,
                max_bytes: self.runtime.record_market_updates_max_bytes,
            },
            rotate_seconds: self.runtime.record_market_updates_rotate_seconds,
            rotate_on_limit: self
                .runtime
                .record_market_updates_rotate_on_limit
                .unwrap_or(false),
            include_kinds: self.runtime.record_market_updates_include_kinds.clone(),
            quote_sample_ms: self.runtime.record_market_updates_quote_sample_ms,
            quote_depth_levels: self.runtime.record_market_updates_quote_depth_levels,
            event_scoped_quotes: self.runtime.record_market_updates_event_scoped_quotes,
        }
    }
}
