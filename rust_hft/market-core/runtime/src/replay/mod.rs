//! Deterministic real-tape replay runner (`deterministic-replay` opt-in feature).
//!
//! Orchestrates the live `Engine`, `AggregationEngine`, `FeedValidityGate`,
//! `AccountLedger`, `DefaultRiskManager<VirtualRiskClock>`, and
//! `SimulatedExecutionClient(ClockMode::VirtualEventTime)` over real recorded
//! Bybit Linear and Binance USD-M wire frames with bit-exact reproducibility.

#![forbid(unsafe_code)]

pub mod driver;
pub mod summary;
pub mod tape_reader;

pub use driver::{ReplayDriver, VirtualRiskClock};
pub use summary::{BboTraceHasher, ExecutionTraceHasher, ReplaySummary};
pub use tape_reader::{
    load_wire_tape, load_wire_tape_from_bytes, LoadedWireTape, ReplayTapeFrame, TapeLoadStats,
};

use std::collections::HashMap;

use engine::EngineConfig;
use hft_core::{AccountId, InstrumentPrecision, Quantity, Symbol, Timestamp, VenueId};
use ports::ExecutionPriceProtection;
use risk::PreTradeRiskConfig;
use rust_decimal::Decimal;

use crate::system_builder::{ClockMode, ReplayClockSource, SimulatedExecutionConfig};

/// Configuration for a deterministic virtual-clock replay run.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    pub venue: VenueId,
    pub clock_source: ReplayClockSource,
    pub simulator_config: SimulatedExecutionConfig,
    pub engine_config: EngineConfig,
    pub risk_config: PreTradeRiskConfig,
    pub default_account: AccountId,
    pub initial_cash_usd: Decimal,
    pub price_protection: ExecutionPriceProtection,
    pub instrument_precisions: HashMap<Symbol, InstrumentPrecision>,
    pub max_allowed_ts_us: Option<Timestamp>,
    pub enable_final_cancel_venue: bool,
}

impl ReplayConfig {
    /// Construct a deterministic replay config for `venue` and `clock_source`
    /// with virtual event time enabled and generous risk/latency bounds.
    pub fn new(venue: VenueId, clock_source: ReplayClockSource) -> Self {
        let simulator_config = SimulatedExecutionConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: clock_source,
            ..Default::default()
        };

        let mut engine_config = EngineConfig::default();
        engine_config.ingestion.stale_threshold_us = 30_000_000;
        engine_config.intent_max_latency_us = 30_000_000;

        let risk_config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity(Decimal::from(1_000_000)),
            max_global_notional: Decimal::from(10_000_000),
            max_orders_per_second: 1_000,
            order_cooldown_ms: 0,
            staleness_threshold_us: 30_000_000,
            starting_balance: Some(Decimal::from(100_000)),
            ..Default::default()
        };

        Self {
            venue,
            clock_source,
            simulator_config,
            engine_config,
            risk_config,
            default_account: AccountId("replay_sim".to_string()),
            initial_cash_usd: Decimal::from(100_000),
            price_protection: ExecutionPriceProtection::VenueQuote,
            instrument_precisions: HashMap::new(),
            max_allowed_ts_us: None,
            enable_final_cancel_venue: true,
        }
    }

    #[must_use]
    pub fn with_simulator_config(mut self, mut config: SimulatedExecutionConfig) -> Self {
        config.clock_mode = ClockMode::VirtualEventTime;
        self.simulator_config = config;
        self
    }

    #[must_use]
    pub fn with_precision(mut self, symbol: Symbol, precision: InstrumentPrecision) -> Self {
        self.instrument_precisions.insert(symbol, precision);
        self
    }

    #[must_use]
    pub fn with_max_allowed_ts_us(mut self, cutoff_us: Timestamp) -> Self {
        self.max_allowed_ts_us = Some(cutoff_us);
        self
    }

    #[must_use]
    pub fn with_initial_cash_usd(mut self, cash_usd: Decimal) -> Self {
        self.initial_cash_usd = cash_usd;
        self.risk_config.starting_balance = Some(cash_usd);
        self
    }
}
