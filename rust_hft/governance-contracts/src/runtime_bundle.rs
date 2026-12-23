//! Fixed executable strategy contracts. Research evidence is verified by the
//! producer; the runtime consumes its sealed projection and deployment approval.
use chrono::{DateTime, Utc};
use hft_factor_dsl::{model_program::FrozenFactorModelV1, validate_live_formula, FactorAst};
use hft_model_runtime::{
    gbdt::LightGbmEnsembleV1,
    micro_transformer::{MicroToxicityGuardConfig, MicroToxicityMode, MicroTransformer30s2mV1},
    ArtifactRef,
};
pub use hft_model_runtime::{
    xs_policy::{FrozenXsAllocatorPolicyV1, XsFactorSignal, XsFeatureNorm, XsRuntimeFeature},
    ManifestId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const MAX_ONNX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ONNX_TENSOR_ELEMENTS: usize = 4 * 1024 * 1024;
pub const LOB_ONNX_PREPROCESSING_VERSION: &str = "lob-relative-price-log-size-v1";
pub const GBDT_WICK_EXPECTED_SYMBOL_COUNT: usize = 36;
pub const GBDT_WICK_EXPECTED_FEATURE_COUNT: usize = 51;
pub const GBDT_WICK_REQUIRED_ANCHOR_SYMBOL: &str = "BTCUSDT";
pub const GBDT_WICK_CB_MODE: &str = "cb_moderate_60m";
pub const XS_POLICY_MIN_SYMBOL_COUNT: usize = 2;
pub const XS_POLICY_MAX_SYMBOL_COUNT: usize = 128;

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum RuntimeBundleError {
    #[error("invalid runtime strategy contract")]
    Invalid,
    #[error("runtime bundle hash does not match its canonical payload")]
    HashMismatch,
    #[error("runtime contract serialization failed")]
    Serialization,
}
pub fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn canonical_hash(value: &impl Serialize) -> Result<String, RuntimeBundleError> {
    struct Writer(Sha256);
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer(Sha256::new());
    serde_json::to_writer(&mut writer, value).map_err(|_| RuntimeBundleError::Serialization)?;
    Ok(hex::encode(writer.0.finalize()))
}
fn require(valid: bool) -> Result<(), RuntimeBundleError> {
    if valid {
        Ok(())
    } else {
        Err(RuntimeBundleError::Invalid)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCosts {
    pub fee_bps: f64,
    pub rebate_bps: f64,
    pub funding_bps: f64,
    pub latency_bps: f64,
    pub slippage_bps: f64,
    pub cross_spread: bool,
    pub position_notional_usd: f64,
    pub capacity_depth_levels: usize,
    pub max_book_depth_fraction: f64,
}
impl RuntimeCosts {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        let disabled = self.position_notional_usd == 0.0
            && self.capacity_depth_levels == 0
            && self.max_book_depth_fraction == 0.0;
        let enabled = self.position_notional_usd.is_finite()
            && self.position_notional_usd > 0.0
            && self.capacity_depth_levels > 0
            && self.max_book_depth_fraction.is_finite()
            && self.max_book_depth_fraction > 0.0
            && self.max_book_depth_fraction <= 1.0;
        require(
            [
                self.fee_bps,
                self.rebate_bps,
                self.funding_bps,
                self.latency_bps,
                self.slippage_bps,
            ]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
                && (disabled || enabled),
        )
    }
    pub fn capacity_enabled(&self) -> bool {
        self.position_notional_usd > 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeExecutionContract {
    pub zero_epsilon: f64,
    pub observation_frequency_millis: u64,
    pub tick_size: String,
    pub step_size: String,
    pub min_notional: String,
    pub costs: RuntimeCosts,
}
impl RuntimeExecutionContract {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        self.costs.validate()?;
        require(
            self.zero_epsilon.is_finite()
                && self.zero_epsilon >= 0.0
                && self.observation_frequency_millis > 0,
        )?;
        for decimal in [&self.tick_size, &self.step_size, &self.min_notional] {
            require(
                decimal
                    .parse::<rust_decimal::Decimal>()
                    .is_ok_and(|v| v > rust_decimal::Decimal::ZERO),
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCexStrategy {
    pub mission_id: String,
    pub precommit_id: String,
    pub venue: String,
    pub market: String,
    pub symbol: String,
    pub executable_formula: FactorAst,
    pub execution: RuntimeExecutionContract,
}
impl RuntimeCexStrategy {
    fn validate(&self) -> Result<(), RuntimeBundleError> {
        require(
            !self.mission_id.trim().is_empty()
                && self.precommit_id == format!("cex-final-precommit:{}", self.mission_id)
                && self.venue == "binance"
                && matches!(self.market.as_str(), "spot" | "usdm")
                && !self.symbol.is_empty()
                && self.symbol == self.symbol.to_ascii_uppercase()
                && self.execution.zero_epsilon.to_bits() == f64::EPSILON.to_bits(),
        )?;
        validate_live_formula(&self.executable_formula).map_err(|_| RuntimeBundleError::Invalid)?;
        self.execution.validate()
    }
    pub fn runtime_contract(&self) -> Result<RuntimeExecutionContract, RuntimeBundleError> {
        self.validate()?;
        Ok(self.execution.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFrozenStrategy {
    pub mission_id: String,
    pub precommit_id: String,
    pub program: FrozenFactorModelV1,
    pub execution: RuntimeExecutionContract,
}
impl RuntimeFrozenStrategy {
    fn validate(&self) -> Result<(), RuntimeBundleError> {
        self.program
            .validate()
            .map_err(|_| RuntimeBundleError::Invalid)?;
        self.execution.validate()?;
        require(
            !self.mission_id.trim().is_empty()
                && self.precommit_id == format!("cex-final-precommit:{}", self.mission_id)
                && self.execution.zero_epsilon == 0.0
                && self.program.observation_frequency_millis
                    == self.execution.observation_frequency_millis
                && self.program.cross_spread == self.execution.costs.cross_spread
                && self.program.base_costs.funding_bps == self.execution.costs.funding_bps
                && self.program.base_costs.one_way_cost_bps
                    == self.execution.costs.fee_bps.max(0.0) - self.execution.costs.rebate_bps
                        + self.execution.costs.latency_bps.max(0.0)
                        + self.execution.costs.slippage_bps,
        )
    }
    pub fn runtime_contract(&self) -> Result<RuntimeExecutionContract, RuntimeBundleError> {
        self.validate()?;
        Ok(self.execution.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TensorElementType {
    Float32,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TensorSpec {
    pub name: String,
    pub element_type: TensorElementType,
    pub dimensions: Vec<Option<usize>>,
}
impl TensorSpec {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        require(
            !self.name.trim().is_empty()
                && !self.dimensions.is_empty()
                && !self.dimensions.contains(&Some(0)),
        )?;
        let mut size = 1usize;
        for dimension in self.dimensions.iter().flatten() {
            size = size
                .checked_mul(*dimension)
                .ok_or(RuntimeBundleError::Invalid)?;
            require(size <= MAX_ONNX_TENSOR_ELEMENTS)?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeOnnxModel {
    pub artifact: ArtifactRef,
    pub byte_len: u64,
    pub opset: u32,
    pub preprocessing_version: String,
    pub inputs: Vec<TensorSpec>,
    pub output: TensorSpec,
}
impl RuntimeOnnxModel {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        require(
            !self.artifact.uri.trim().is_empty()
                && self.artifact.content_type == "application/onnx"
                && self.byte_len > 0
                && self.byte_len <= MAX_ONNX_ARTIFACT_BYTES
                && self.opset > 0
                && self.preprocessing_version == LOB_ONNX_PREPROCESSING_VERSION
                && !self.inputs.is_empty()
                && self.artifact.checksum.as_ref().is_some_and(|s| digest(s)),
        )?;
        for input in &self.inputs {
            input.validate()?;
        }
        self.output.validate()
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSymbolPrecision {
    pub symbol: String,
    pub tick_size: f64,
    pub qty_step: f64,
    pub min_order_qty: f64,
    pub min_notional_value: f64,
}

impl RuntimeSymbolPrecision {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        require(
            !self.symbol.trim().is_empty()
                && self.symbol == self.symbol.to_ascii_uppercase()
                && !self.symbol.chars().any(char::is_whitespace)
                && [
                    self.tick_size,
                    self.qty_step,
                    self.min_order_qty,
                    self.min_notional_value,
                ]
                .into_iter()
                .all(|value| value.is_finite() && value > 0.0),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeMicroToxicityGuard {
    pub mode: MicroToxicityMode,
    pub bid_pull_threshold_bps: f64,
    pub ask_pull_threshold_bps: f64,
    pub min_eval_interval_ms: i64,
    pub require_full_warmup: bool,
    pub model: MicroTransformer30s2mV1,
}

impl RuntimeMicroToxicityGuard {
    pub fn guard_config(&self) -> MicroToxicityGuardConfig {
        MicroToxicityGuardConfig {
            mode: self.mode,
            bid_pull_threshold_bps: self.bid_pull_threshold_bps,
            ask_pull_threshold_bps: self.ask_pull_threshold_bps,
            min_eval_interval_ms: self.min_eval_interval_ms,
            require_full_warmup: self.require_full_warmup,
        }
    }

    pub fn validate(&self, expected_symbols: &[String]) -> Result<(), RuntimeBundleError> {
        self.guard_config()
            .validate()
            .map_err(|_| RuntimeBundleError::Invalid)?;
        let prepared = self
            .model
            .prepare()
            .map_err(|_| RuntimeBundleError::Invalid)?;
        require(prepared.symbols() == expected_symbols)
    }
}

/// Optional continuous regime-conditioned slot-sizing multipliers (RSI-R31 `P2`/`P4`).
/// Strictly bounded within `(0.0, 1.0]` and monotonic (`isolated <= partial_sync <= broad_sync`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRegimeSizingPolicy {
    pub isolated_mult: f64,
    pub partial_sync_mult: f64,
    pub broad_sync_mult: f64,
}

impl RuntimeRegimeSizingPolicy {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        for val in [
            self.isolated_mult,
            self.partial_sync_mult,
            self.broad_sync_mult,
        ] {
            require(val.is_finite() && val > 0.0 && val <= 1.0)?;
        }
        require(
            self.isolated_mult <= self.partial_sync_mult
                && self.partial_sync_mult <= self.broad_sync_mult,
        )
    }
}

/// Optional in-support dual-depth routing policy (RSI-R31 `P6`/`P7`/`P2` on `{120, 200}bp`).
/// Secondary depth is strictly constrained to `120.0 bps` inside Strategy B v2's trained support.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDualDepthRoutingPolicy {
    pub secondary_depth_bps: f64,
    pub allow_secondary_in_isolated: bool,
    pub allow_secondary_in_partial_sync: bool,
    pub allow_secondary_in_broad_sync: bool,
}

impl RuntimeDualDepthRoutingPolicy {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        require(
            self.secondary_depth_bps.is_finite()
                && (self.secondary_depth_bps - 120.0).abs() <= 1e-12
                && self.allow_secondary_in_broad_sync
                && (!self.allow_secondary_in_isolated || self.allow_secondary_in_partial_sync),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeGbdtWickStrategy {
    pub mission_id: String,
    pub precommit_id: String,
    pub model: LightGbmEnsembleV1,
    pub venue: String,
    pub market: String,
    pub symbols: Vec<String>,
    pub symbol_precisions: Vec<RuntimeSymbolPrecision>,
    pub depth_bps: f64,
    pub catastrophic_sl_bps: f64,
    pub max_concurrent: usize,
    pub max_per_symbol: usize,
    pub cb_mode: String,
    pub cb_cooldown_minutes: u64,
    pub ttl_minutes: u64,
    pub grace_window_ms: u64,
    pub ttl_slippage_bps: f64,
    pub sl_slippage_bps: f64,
    pub ioc_retry_max: u32,
    pub ioc_retry_interval_ms: u64,
    pub ioc_retry_widen_bps: f64,
    pub ioc_slippage_cap_bps: f64,
    pub tp_post_only_fallback_slippage_bps: f64,
    pub daily_kill_switch_pct: f64,
    pub emergency_max_dd_halt_pct: f64,
    pub under_alloc_warn_ratio: f64,
    pub starting_balance_usd: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub funding_bps: f64,
    pub fill_delay_ms: u64,
    pub cancel_delay_ms: u64,
    #[serde(default)]
    pub state_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micro_toxicity_guard: Option<RuntimeMicroToxicityGuard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime_sizing: Option<RuntimeRegimeSizingPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dual_depth_routing: Option<RuntimeDualDepthRoutingPolicy>,
}

impl RuntimeGbdtWickStrategy {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        let valid_venue_market_precommit = match (self.venue.as_str(), self.market.as_str()) {
            ("bybit", "linear") => {
                self.precommit_id == format!("bybit-gbdt-wick-precommit:{}", self.mission_id)
            }
            ("binance", "usdm") => {
                self.precommit_id == format!("binance-gbdt-wick-precommit:{}", self.mission_id)
            }
            _ => false,
        };
        require(
            !self.mission_id.trim().is_empty()
                && valid_venue_market_precommit
                && self.symbols.len() == GBDT_WICK_EXPECTED_SYMBOL_COUNT
                && self.symbol_precisions.len() == GBDT_WICK_EXPECTED_SYMBOL_COUNT
                && self.model.feature_names.len() == GBDT_WICK_EXPECTED_FEATURE_COUNT,
        )?;
        self.model
            .prepare()
            .map_err(|_| RuntimeBundleError::Invalid)?;

        let mut symbol_set = BTreeSet::new();
        for symbol in &self.symbols {
            require(
                !symbol.trim().is_empty()
                    && *symbol == symbol.to_ascii_uppercase()
                    && !symbol.chars().any(char::is_whitespace)
                    && symbol_set.insert(symbol.as_str()),
            )?;
        }
        require(symbol_set.contains(GBDT_WICK_REQUIRED_ANCHOR_SYMBOL))?;

        let mut precision_set = BTreeSet::new();
        for precision in &self.symbol_precisions {
            precision.validate()?;
            require(
                symbol_set.contains(precision.symbol.as_str())
                    && precision_set.insert(precision.symbol.as_str()),
            )?;
        }
        require(precision_set == symbol_set)?;

        require(
            self.depth_bps.is_finite()
                && self.depth_bps > 0.0
                && self.depth_bps < 10_000.0
                && self.catastrophic_sl_bps.is_finite()
                && self.catastrophic_sl_bps > 0.0
                && self.catastrophic_sl_bps < 10_000.0
                && (1..=GBDT_WICK_EXPECTED_SYMBOL_COUNT).contains(&self.max_concurrent)
                && (1..=self.max_concurrent).contains(&self.max_per_symbol)
                && self.cb_mode == GBDT_WICK_CB_MODE
                && self.cb_cooldown_minutes > 0
                && self.ttl_minutes > 0
                && self.grace_window_ms <= 60_000
                && self.ttl_slippage_bps.is_finite()
                && self.ttl_slippage_bps > 0.0
                && self.ttl_slippage_bps <= 10_000.0
                && self.sl_slippage_bps.is_finite()
                && self.sl_slippage_bps > 0.0
                && self.sl_slippage_bps <= 10_000.0
                && self.ioc_retry_max <= 100
                && self.ioc_retry_interval_ms <= 60_000
                && self.ioc_retry_widen_bps.is_finite()
                && self.ioc_retry_widen_bps >= 0.0
                && self.ioc_retry_widen_bps <= 10_000.0
                && self.ioc_slippage_cap_bps.is_finite()
                && self.ioc_slippage_cap_bps > 0.0
                && self.ioc_slippage_cap_bps <= 10_000.0
                && self.ioc_slippage_cap_bps >= self.ttl_slippage_bps
                && self.ioc_slippage_cap_bps >= self.sl_slippage_bps
                && self.tp_post_only_fallback_slippage_bps.is_finite()
                && self.tp_post_only_fallback_slippage_bps > 0.0
                && self.tp_post_only_fallback_slippage_bps <= 10_000.0
                && self.daily_kill_switch_pct.is_finite()
                && self.daily_kill_switch_pct < 0.0
                && self.daily_kill_switch_pct > -100.0
                && self.emergency_max_dd_halt_pct.is_finite()
                && self.emergency_max_dd_halt_pct > 0.0
                && self.emergency_max_dd_halt_pct < 100.0
                && self.under_alloc_warn_ratio.is_finite()
                && self.under_alloc_warn_ratio > 0.0
                && self.under_alloc_warn_ratio <= 1.0
                && self.starting_balance_usd.is_finite()
                && self.starting_balance_usd > 0.0
                && self.maker_fee_bps.is_finite()
                && self.maker_fee_bps >= 0.0
                && self.maker_fee_bps <= 1_000.0
                && self.taker_fee_bps.is_finite()
                && self.taker_fee_bps >= 0.0
                && self.taker_fee_bps <= 1_000.0
                && self.funding_bps.is_finite()
                && self.funding_bps == 0.0
                && self.fill_delay_ms <= 60_000
                && self.cancel_delay_ms <= 60_000,
        )?;

        if let Some(state_path) = self.state_path.as_deref() {
            require(
                !state_path.trim().is_empty()
                    && !state_path.contains('\0')
                    && !state_path.split(['/', '\\']).any(|segment| segment == "..")
                    && !std::path::Path::new(state_path)
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir)),
            )?;
        }

        if let Some(guard) = self.micro_toxicity_guard.as_ref() {
            guard.validate(&self.symbols)?;
        }
        if let Some(policy) = self.regime_sizing.as_ref() {
            policy.validate()?;
        }
        if let Some(routing) = self.dual_depth_routing.as_ref() {
            routing.validate()?;
            require(self.model.rolling_seed_scores_120.is_some())?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeXsPolicyStrategy {
    pub study_id: String,
    pub precommit_id: String,
    pub venue: String,
    pub market: String,
    pub symbols: Vec<String>,
    pub symbol_precisions: Vec<RuntimeSymbolPrecision>,
    pub starting_balance_usd: f64,
    #[serde(default)]
    pub cross_spread: bool,
    pub policy: FrozenXsAllocatorPolicyV1,
}

impl RuntimeXsPolicyStrategy {
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        let valid_venue_market_precommit = match (self.venue.as_str(), self.market.as_str()) {
            ("bybit", "linear") => {
                self.precommit_id == format!("bybit-xs-policy-precommit:{}", self.study_id)
            }
            ("binance", "usdm") => {
                self.precommit_id == format!("binance-xs-policy-precommit:{}", self.study_id)
            }
            _ => false,
        };
        require(
            !self.study_id.trim().is_empty()
                && valid_venue_market_precommit
                && (XS_POLICY_MIN_SYMBOL_COUNT..=XS_POLICY_MAX_SYMBOL_COUNT)
                    .contains(&self.symbols.len())
                && self.symbol_precisions.len() == self.symbols.len()
                && self.starting_balance_usd.is_finite()
                && self.starting_balance_usd > 0.0,
        )?;
        self.policy
            .validate()
            .map_err(|_| RuntimeBundleError::Invalid)?;

        let mut symbol_set = BTreeSet::new();
        for symbol in &self.symbols {
            require(
                !symbol.trim().is_empty()
                    && *symbol == symbol.to_ascii_uppercase()
                    && !symbol.chars().any(char::is_whitespace)
                    && symbol_set.insert(symbol.as_str()),
            )?;
        }
        require(symbol_set.contains(GBDT_WICK_REQUIRED_ANCHOR_SYMBOL))?;

        let mut precision_set = BTreeSet::new();
        for precision in &self.symbol_precisions {
            precision.validate()?;
            require(
                symbol_set.contains(precision.symbol.as_str())
                    && precision_set.insert(precision.symbol.as_str()),
            )?;
        }
        require(precision_set == symbol_set)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuntimeArtifact {
    ProbabilityReversal {
        spec: Box<hft_model_runtime::prediction_probability::ProbabilityReversalSpecV1>,
    },
    Formula {
        ast: FactorAst,
    },
    Onnx {
        model: RuntimeOnnxModel,
    },
    CexFourStage {
        strategy: RuntimeCexStrategy,
    },
    FrozenModel {
        strategy: Box<RuntimeFrozenStrategy>,
    },
    GbdtWick {
        strategy: Box<RuntimeGbdtWickStrategy>,
    },
    XsPolicy {
        strategy: Box<RuntimeXsPolicyStrategy>,
    },
}
impl RuntimeArtifact {
    fn validate(&self) -> Result<(), RuntimeBundleError> {
        match self {
            Self::ProbabilityReversal { spec } => {
                spec.validate().map_err(|_| RuntimeBundleError::Invalid)
            }
            Self::Formula { ast } => require(
                validate_live_formula(ast)
                    .map_err(|_| RuntimeBundleError::Invalid)?
                    .history_rows
                    == 1,
            ),
            Self::Onnx { model } => model.validate(),
            Self::CexFourStage { strategy } => strategy.validate(),
            Self::FrozenModel { strategy } => strategy.validate(),
            Self::GbdtWick { strategy } => strategy.validate(),
            Self::XsPolicy { strategy } => strategy.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeBundle {
    pub schema_version: String,
    pub source_bundle_hash: String,
    pub bundle_id: String,
    pub candidate_id: String,
    pub candidate_content_hash: String,
    pub dataset_manifest_id: ManifestId,
    pub evaluator_version: String,
    pub evaluation_protocol_hash: String,
    pub evaluator_config_hash: String,
    pub evaluation_metrics_hash: String,
    pub sealed_evaluation_hash: String,
    pub artifact: RuntimeArtifact,
    pub bundle_hash: String,
    pub created_at: DateTime<Utc>,
}
impl RuntimeBundle {
    pub fn finalize(mut self) -> Result<Self, RuntimeBundleError> {
        self.validate_fields()?;
        self.bundle_hash = self.calculated_hash()?;
        Ok(self)
    }
    pub fn validate(&self) -> Result<(), RuntimeBundleError> {
        self.validate_fields()?;
        require(digest(&self.bundle_hash))?;
        if self.bundle_hash != self.calculated_hash()? {
            return Err(RuntimeBundleError::HashMismatch);
        }
        Ok(())
    }
    fn validate_fields(&self) -> Result<(), RuntimeBundleError> {
        require(
            self.schema_version == "monday.runtime_bundle.v1"
                && !self.bundle_id.trim().is_empty()
                && !self.candidate_id.trim().is_empty()
                && !self.evaluator_version.trim().is_empty()
                && [
                    &self.source_bundle_hash,
                    &self.candidate_content_hash,
                    &self.evaluation_protocol_hash,
                    &self.evaluator_config_hash,
                    &self.evaluation_metrics_hash,
                    &self.sealed_evaluation_hash,
                ]
                .into_iter()
                .all(|s| digest(s)),
        )?;
        self.dataset_manifest_id
            .validate()
            .map_err(|_| RuntimeBundleError::Invalid)?;
        self.artifact.validate()
    }
    pub fn calculated_hash(&self) -> Result<String, RuntimeBundleError> {
        canonical_hash(&(
            &self.schema_version,
            &self.source_bundle_hash,
            &self.bundle_id,
            &self.candidate_id,
            &self.candidate_content_hash,
            &self.dataset_manifest_id,
            &self.evaluator_version,
            &self.evaluation_protocol_hash,
            &self.evaluator_config_hash,
            &self.evaluation_metrics_hash,
            &self.sealed_evaluation_hash,
            &self.artifact,
            &self.created_at,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> RuntimeBundle {
        serde_json::from_value(serde_json::json!({
            "schema_version":"monday.runtime_bundle.v1","source_bundle_hash":"a".repeat(64),
            "bundle_id":"bundle","candidate_id":"candidate","candidate_content_hash":"b".repeat(64),
            "dataset_manifest_id":"dataset","evaluator_version":"sealed-holdout-v5",
            "evaluation_protocol_hash":"c".repeat(64),"evaluator_config_hash":"d".repeat(64),
            "evaluation_metrics_hash":"e".repeat(64),"sealed_evaluation_hash":"f".repeat(64),
            "artifact":{"Formula":{"ast":{"Terminal":{"Field":"book_imbalance"}}}},
            "bundle_hash":"","created_at":"2026-10-05T00:00:00Z"
        }))
        .unwrap()
    }
    #[test]
    fn changed_executable_or_source_is_not_the_approved_runtime_artifact() {
        let sealed = fixture().finalize().unwrap();
        for field in 0..5 {
            let mut changed = sealed.clone();
            match field {
                0 => changed.source_bundle_hash = "1".repeat(64),
                1 => changed.bundle_id.push_str("-changed"),
                2 => changed.candidate_id.push_str("-changed"),
                3 => changed.created_at += chrono::Duration::seconds(1),
                _ => {
                    changed.artifact = RuntimeArtifact::Formula {
                        ast: serde_json::from_value(
                            serde_json::json!({"Terminal":{"Field":"mid_price"}}),
                        )
                        .unwrap(),
                    }
                }
            }
            assert_eq!(changed.validate(), Err(RuntimeBundleError::HashMismatch));
        }
        let mut old = serde_json::to_value(sealed).unwrap();
        old.as_object_mut().unwrap().remove("schema_version");
        old.as_object_mut().unwrap().remove("source_bundle_hash");
        assert!(serde_json::from_value::<RuntimeBundle>(old).is_err());
    }
    #[test]
    fn runtime_limits_cannot_accept_unusable_precision_or_costs() {
        let mut contract = RuntimeExecutionContract {
            zero_epsilon: f64::EPSILON,
            observation_frequency_millis: 1000,
            tick_size: "0.01".into(),
            step_size: "0.001".into(),
            min_notional: "5".into(),
            costs: RuntimeCosts {
                fee_bps: 1.0,
                rebate_bps: 0.0,
                funding_bps: 0.0,
                latency_bps: 0.0,
                slippage_bps: 0.0,
                cross_spread: true,
                position_notional_usd: 0.0,
                capacity_depth_levels: 0,
                max_book_depth_fraction: 0.0,
            },
        };
        contract.validate().unwrap();
        contract.tick_size = "0".into();
        assert!(contract.validate().is_err());
        contract.tick_size = "0.01".into();
        contract.costs.fee_bps = f64::NAN;
        assert!(contract.validate().is_err());
    }

    const STRATEGY_B_36_SYMBOLS: [&str; 36] = [
        "BTCUSDT",
        "ETHUSDT",
        "SOLUSDT",
        "BNBUSDT",
        "XRPUSDT",
        "DOGEUSDT",
        "ADAUSDT",
        "AVAXUSDT",
        "SUIUSDT",
        "LINKUSDT",
        "LTCUSDT",
        "BCHUSDT",
        "NEARUSDT",
        "UNIUSDT",
        "AAVEUSDT",
        "TAOUSDT",
        "HYPEUSDT",
        "ENAUSDT",
        "WLDUSDT",
        "XMRUSDT",
        "ZECUSDT",
        "1000PEPEUSDT",
        "ARBUSDT",
        "INJUSDT",
        "TRUMPUSDT",
        "FARTCOINUSDT",
        "PENGUUSDT",
        "MEMEUSDT",
        "STRKUSDT",
        "ONDOUSDT",
        "TIAUSDT",
        "ETHFIUSDT",
        "OPUSDT",
        "APTUSDT",
        "JUPUSDT",
        "WIFUSDT",
    ];

    fn load_committed_strategy_b_model() -> LightGbmEnsembleV1 {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let manifest_dir =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
        let path = std::path::Path::new(&manifest_dir)
            .join("../shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz");
        let file = std::fs::File::open(path).expect("committed strategy_b_gbdt_v2.json.gz");
        let mut decoder = GzDecoder::new(file);
        let mut raw = String::new();
        decoder
            .read_to_string(&mut raw)
            .expect("decompress strategy_b_gbdt_v2.json.gz");
        LightGbmEnsembleV1::from_strategy_b_model_json(&raw).expect("valid committed model")
    }

    fn gbdt_wick_strategy_fixture() -> RuntimeGbdtWickStrategy {
        let symbols: Vec<String> = STRATEGY_B_36_SYMBOLS
            .iter()
            .map(|symbol| (*symbol).to_string())
            .collect();
        let symbol_precisions = symbols
            .iter()
            .map(|symbol| RuntimeSymbolPrecision {
                symbol: symbol.clone(),
                tick_size: 0.01,
                qty_step: 0.001,
                min_order_qty: 0.001,
                min_notional_value: 5.0,
            })
            .collect();
        RuntimeGbdtWickStrategy {
            mission_id: "strategy-b-v2-soak-202612".to_string(),
            precommit_id: "bybit-gbdt-wick-precommit:strategy-b-v2-soak-202612".to_string(),
            model: load_committed_strategy_b_model(),
            venue: "bybit".to_string(),
            market: "linear".to_string(),
            symbols,
            symbol_precisions,
            depth_bps: 200.0,
            catastrophic_sl_bps: 800.0,
            max_concurrent: 4,
            max_per_symbol: 1,
            cb_mode: "cb_moderate_60m".to_string(),
            cb_cooldown_minutes: 60,
            ttl_minutes: 60,
            grace_window_ms: 1500,
            ttl_slippage_bps: 100.0,
            sl_slippage_bps: 150.0,
            ioc_retry_max: 3,
            ioc_retry_interval_ms: 500,
            ioc_retry_widen_bps: 50.0,
            ioc_slippage_cap_bps: 250.0,
            tp_post_only_fallback_slippage_bps: 50.0,
            daily_kill_switch_pct: -5.0,
            emergency_max_dd_halt_pct: 15.0,
            under_alloc_warn_ratio: 0.60,
            starting_balance_usd: 1_000.0,
            maker_fee_bps: 2.0,
            taker_fee_bps: 5.5,
            funding_bps: 0.0,
            fill_delay_ms: 250,
            cancel_delay_ms: 250,
            state_path: Some("/app/state/strategy_b_v2_state.json".to_string()),
            micro_toxicity_guard: None,
            regime_sizing: None,
            dual_depth_routing: None,
        }
    }

    fn load_committed_micro_transformer_model() -> MicroTransformer30s2mV1 {
        let manifest_dir =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test");
        let path = std::path::Path::new(&manifest_dir)
            .join("../shared/model-runtime/tests/fixtures/micro_transformer_r29_s42.json.gz");
        let file =
            std::fs::File::open(path).expect("open committed micro_transformer_r29_s42.json.gz");
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut raw = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut raw)
            .expect("decompress micro_transformer_r29_s42.json.gz");
        MicroTransformer30s2mV1::from_json(&raw).expect("valid committed micro transformer")
    }

    #[test]
    fn gbdt_wick_bundle_finalizes_validates_and_detects_tampering() {
        let mut bundle = fixture();
        bundle.bundle_id = "bundle-gbdt-wick-v2".to_string();
        bundle.candidate_id = "sv:strategy-b-gbdt-v2".to_string();
        bundle.artifact = RuntimeArtifact::GbdtWick {
            strategy: Box::new(gbdt_wick_strategy_fixture()),
        };

        let sealed = bundle.finalize().expect("valid gbdt wick bundle finalizes");
        sealed.validate().expect("sealed bundle validates");

        let json = serde_json::to_string(&sealed).expect("serialize gbdt wick bundle");
        let reparsed: RuntimeBundle =
            serde_json::from_str(&json).expect("deserialize gbdt wick bundle");
        assert_eq!(reparsed, sealed);
        reparsed.validate().expect("reparsed bundle validates");

        let mut tampered = sealed.clone();
        if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
            strategy.starting_balance_usd = 2_000.0;
        }
        assert_eq!(tampered.validate(), Err(RuntimeBundleError::HashMismatch));
    }

    #[test]
    fn gbdt_wick_strategy_rejects_invalid_contract_invariants() {
        let base = gbdt_wick_strategy_fixture();
        base.validate().expect("baseline valid");

        let mut wrong_venue = base.clone();
        wrong_venue.venue = "okx".to_string();
        assert_eq!(wrong_venue.validate(), Err(RuntimeBundleError::Invalid));

        let mut mismatched_binance_linear = base.clone();
        mismatched_binance_linear.venue = "binance".to_string();
        assert_eq!(
            mismatched_binance_linear.validate(),
            Err(RuntimeBundleError::Invalid)
        );

        let mut mismatched_bybit_usdm = base.clone();
        mismatched_bybit_usdm.market = "usdm".to_string();
        assert_eq!(
            mismatched_bybit_usdm.validate(),
            Err(RuntimeBundleError::Invalid)
        );

        let mut binance_usdm = base.clone();
        binance_usdm.venue = "binance".to_string();
        binance_usdm.market = "usdm".to_string();
        binance_usdm.taker_fee_bps = 5.0;
        // Wrong precommit prefix must still fail closed.
        assert_eq!(binance_usdm.validate(), Err(RuntimeBundleError::Invalid));
        binance_usdm.precommit_id =
            format!("binance-gbdt-wick-precommit:{}", binance_usdm.mission_id);
        binance_usdm
            .validate()
            .expect("valid binance usdm gbdt wick strategy validates");

        let mut wrong_market = base.clone();
        wrong_market.market = "spot".to_string();
        assert_eq!(wrong_market.validate(), Err(RuntimeBundleError::Invalid));

        let mut wrong_precommit = base.clone();
        wrong_precommit.precommit_id = "cex-final-precommit:other".to_string();
        assert_eq!(wrong_precommit.validate(), Err(RuntimeBundleError::Invalid));

        let mut missing_btc = base.clone();
        missing_btc.symbols[0] = "NOTBTCUSDT".to_string();
        missing_btc.symbol_precisions[0].symbol = "NOTBTCUSDT".to_string();
        assert_eq!(missing_btc.validate(), Err(RuntimeBundleError::Invalid));

        let mut too_few_symbols = base.clone();
        too_few_symbols.symbols.pop();
        too_few_symbols.symbol_precisions.pop();
        assert_eq!(too_few_symbols.validate(), Err(RuntimeBundleError::Invalid));

        let mut nonzero_funding = base.clone();
        nonzero_funding.funding_bps = 0.01;
        assert_eq!(nonzero_funding.validate(), Err(RuntimeBundleError::Invalid));

        let mut positive_kill = base.clone();
        positive_kill.daily_kill_switch_pct = 5.0;
        assert_eq!(positive_kill.validate(), Err(RuntimeBundleError::Invalid));

        let mut bad_cb_mode = base.clone();
        bad_cb_mode.cb_mode = "disabled".to_string();
        assert_eq!(bad_cb_mode.validate(), Err(RuntimeBundleError::Invalid));

        let mut bad_state_traversal = base.clone();
        bad_state_traversal.state_path = Some("/app/state/../etc/passwd".to_string());
        assert_eq!(
            bad_state_traversal.validate(),
            Err(RuntimeBundleError::Invalid)
        );

        let mut bad_state_nul = base.clone();
        bad_state_nul.state_path = Some("/app/state/foo\0bar".to_string());
        assert_eq!(bad_state_nul.validate(), Err(RuntimeBundleError::Invalid));

        let mut corrupt_model = base.clone();
        corrupt_model.model.lgbm_clf_std_model = "not a lightgbm model".to_string();
        assert_eq!(corrupt_model.validate(), Err(RuntimeBundleError::Invalid));
    }

    #[test]
    fn gbdt_wick_micro_toxicity_guard_is_backward_compatible_and_fail_closed() {
        let base = gbdt_wick_strategy_fixture();
        let base_json = serde_json::to_string(&base).expect("serialize base strategy");
        assert!(
            !base_json.contains("micro_toxicity_guard"),
            "omitting micro_toxicity_guard when None preserves bit-identical canonical hashes"
        );

        let guard = RuntimeMicroToxicityGuard {
            mode: MicroToxicityMode::Shadow,
            bid_pull_threshold_bps: 3.0,
            ask_pull_threshold_bps: 3.0,
            min_eval_interval_ms: 250,
            require_full_warmup: true,
            model: load_committed_micro_transformer_model(),
        };

        let mut with_guard = base.clone();
        with_guard.micro_toxicity_guard = Some(guard.clone());
        with_guard.validate().expect("shadow micro guard validates");

        let mut bundle = fixture();
        bundle.bundle_id = "bundle-gbdt-wick-v2-micro-shadow".to_string();
        bundle.candidate_id = "sv:strategy-b-gbdt-v2-micro-shadow".to_string();
        bundle.artifact = RuntimeArtifact::GbdtWick {
            strategy: Box::new(with_guard.clone()),
        };
        let sealed = bundle.finalize().expect("finalize with micro guard");
        sealed.validate().expect("validate sealed with micro guard");
        let json = serde_json::to_string(&sealed).expect("serialize");
        let reparsed: RuntimeBundle = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(reparsed, sealed);
        reparsed.validate().expect("reparsed validates");

        let mut active = with_guard.clone();
        active.micro_toxicity_guard.as_mut().unwrap().mode = MicroToxicityMode::ActiveBidGuard;
        active.validate().expect("active micro guard validates");

        let mut bad_threshold = with_guard.clone();
        bad_threshold
            .micro_toxicity_guard
            .as_mut()
            .unwrap()
            .bid_pull_threshold_bps = 0.0;
        assert_eq!(bad_threshold.validate(), Err(RuntimeBundleError::Invalid));

        let mut bad_interval = with_guard.clone();
        bad_interval
            .micro_toxicity_guard
            .as_mut()
            .unwrap()
            .min_eval_interval_ms = 10;
        assert_eq!(bad_interval.validate(), Err(RuntimeBundleError::Invalid));

        let mut bad_sha = with_guard.clone();
        bad_sha
            .micro_toxicity_guard
            .as_mut()
            .unwrap()
            .model
            .model_sha256 = "0".repeat(64);
        assert_eq!(bad_sha.validate(), Err(RuntimeBundleError::Invalid));

        let mut swapped_symbols = with_guard.clone();
        swapped_symbols
            .micro_toxicity_guard
            .as_mut()
            .unwrap()
            .model
            .symbols
            .swap(1, 2);
        assert_eq!(swapped_symbols.validate(), Err(RuntimeBundleError::Invalid));
    }

    #[test]
    fn gbdt_wick_regime_sizing_is_backward_compatible_and_fail_closed() {
        let base = gbdt_wick_strategy_fixture();
        let base_json = serde_json::to_string(&base).expect("serialize base strategy");
        assert!(
            !base_json.contains("regime_sizing"),
            "omitting regime_sizing when None preserves bit-identical canonical hashes"
        );

        let mut with_p2 = base.clone();
        with_p2.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
        with_p2.validate().expect("P2 soft sizing validates");

        let mut bundle = fixture();
        bundle.bundle_id = "bundle-gbdt-wick-v2-r31-p2".to_string();
        bundle.candidate_id = "sv:strategy-b-gbdt-v2-r31-p2".to_string();
        bundle.artifact = RuntimeArtifact::GbdtWick {
            strategy: Box::new(with_p2.clone()),
        };
        let sealed = bundle.finalize().expect("finalize with regime sizing");
        sealed
            .validate()
            .expect("validate sealed with regime sizing");
        let reparsed: RuntimeBundle =
            serde_json::from_str(&serde_json::to_string(&sealed).expect("serialize"))
                .expect("deserialize");
        assert_eq!(reparsed, sealed);
        reparsed.validate().expect("reparsed validates");

        let mut tampered = sealed;
        if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
            strategy.regime_sizing.as_mut().unwrap().isolated_mult = 0.50;
        }
        assert_eq!(tampered.validate(), Err(RuntimeBundleError::HashMismatch));

        for bad in [
            RuntimeRegimeSizingPolicy {
                isolated_mult: 0.0,
                partial_sync_mult: 0.50,
                broad_sync_mult: 1.00,
            },
            RuntimeRegimeSizingPolicy {
                isolated_mult: 0.25,
                partial_sync_mult: 0.50,
                broad_sync_mult: 1.25,
            },
            RuntimeRegimeSizingPolicy {
                isolated_mult: 0.75,
                partial_sync_mult: 0.50,
                broad_sync_mult: 1.00,
            },
            RuntimeRegimeSizingPolicy {
                isolated_mult: f64::NAN,
                partial_sync_mult: 0.50,
                broad_sync_mult: 1.00,
            },
        ] {
            let mut s = base.clone();
            s.regime_sizing = Some(bad);
            assert_eq!(s.validate(), Err(RuntimeBundleError::Invalid));
        }
    }

    #[test]
    fn gbdt_wick_dual_depth_routing_is_backward_compatible_and_fail_closed() {
        let base = gbdt_wick_strategy_fixture();
        let base_json = serde_json::to_string(&base).expect("serialize base strategy");
        assert!(
            !base_json.contains("dual_depth_routing")
                && !base_json.contains("rolling_seed_scores_120"),
            "omitting dual-depth fields when None preserves bit-identical canonical hashes"
        );

        let p6 = RuntimeDualDepthRoutingPolicy {
            secondary_depth_bps: 120.0,
            allow_secondary_in_isolated: false,
            allow_secondary_in_partial_sync: false,
            allow_secondary_in_broad_sync: true,
        };

        // Missing rolling_seed_scores_120 must fail closed.
        let mut missing_120_seed = base.clone();
        missing_120_seed.dual_depth_routing = Some(p6);
        assert_eq!(
            missing_120_seed.validate(),
            Err(RuntimeBundleError::Invalid)
        );

        let mut with_p6 = base.clone();
        with_p6.model.rolling_seed_scores_120 = Some(vec![0.52; 25]);
        with_p6.regime_sizing = Some(RuntimeRegimeSizingPolicy {
            isolated_mult: 0.25,
            partial_sync_mult: 0.50,
            broad_sync_mult: 1.00,
        });
        with_p6.dual_depth_routing = Some(p6);
        with_p6
            .validate()
            .expect("P6 dual-depth strategy validates");

        let mut bundle = fixture();
        bundle.bundle_id = "bundle-gbdt-wick-v2-r31-p6".to_string();
        bundle.candidate_id = "sv:strategy-b-gbdt-v2-r31-p6".to_string();
        bundle.artifact = RuntimeArtifact::GbdtWick {
            strategy: Box::new(with_p6.clone()),
        };
        let sealed = bundle.finalize().expect("finalize P6 bundle");
        sealed.validate().expect("validate sealed P6 bundle");
        let reparsed: RuntimeBundle =
            serde_json::from_str(&serde_json::to_string(&sealed).expect("serialize"))
                .expect("deserialize");
        assert_eq!(reparsed, sealed);
        reparsed.validate().expect("reparsed validates");

        let mut tampered = sealed;
        if let RuntimeArtifact::GbdtWick { strategy } = &mut tampered.artifact {
            strategy
                .dual_depth_routing
                .as_mut()
                .unwrap()
                .allow_secondary_in_partial_sync = true;
        }
        assert_eq!(tampered.validate(), Err(RuntimeBundleError::HashMismatch));

        for bad in [
            RuntimeDualDepthRoutingPolicy {
                secondary_depth_bps: 80.0,
                allow_secondary_in_isolated: false,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: true,
            },
            RuntimeDualDepthRoutingPolicy {
                secondary_depth_bps: 120.0,
                allow_secondary_in_isolated: false,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: false,
            },
            RuntimeDualDepthRoutingPolicy {
                secondary_depth_bps: 120.0,
                allow_secondary_in_isolated: true,
                allow_secondary_in_partial_sync: false,
                allow_secondary_in_broad_sync: true,
            },
        ] {
            let mut s = with_p6.clone();
            s.dual_depth_routing = Some(bad);
            assert_eq!(s.validate(), Err(RuntimeBundleError::Invalid));
        }
    }
}
