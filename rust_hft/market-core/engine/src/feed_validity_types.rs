//! Configuration and state types for [`crate::feed_validity::FeedValidityGate`].

#![forbid(unsafe_code)]

use hft_core::{Timestamp, VenueSymbol};
use ports::MarketEvent;

pub const DEFAULT_FEED_STALE_AGE_US: u64 = 30_000_000;
pub const DEFAULT_FEED_FRESH_AGE_US: u64 = 2_000_000;
pub const DEFAULT_FEED_SILENCE_LIMIT_US: u64 = 30_000_000;
pub const DEFAULT_FEED_GAP_HOLD_US: u64 = 10_000_000;
pub const DEFAULT_MAX_COMPARABLE_CLOCK_SKEW_US: u64 = 86_400_000_000;
pub const DEFAULT_STALE_CLEANUP_INTERVAL_US: u64 = 1_000_000;

/// Cause of a [`FeedValidity::Stale`] transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    ArrivalLag,
    Silence,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FeedValidity {
    #[default]
    NotSeeded,
    Valid,
    Stale {
        since_us: Timestamp,
        reason: StaleReason,
    },
    Crossed {
        since_us: Timestamp,
    },
    Gapped {
        until_us: Timestamp,
    },
}

impl FeedValidity {
    #[inline]
    pub const fn is_valid(self) -> bool {
        matches!(self, Self::Valid)
    }

    #[inline]
    pub const fn is_faulted(self) -> bool {
        !matches!(self, Self::NotSeeded | Self::Valid)
    }
}

/// Configurable thresholds for [`crate::feed_validity::FeedValidityGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedValidityConfig {
    pub stale_age_us: u64,
    pub fresh_age_us: u64,
    pub silence_limit_us: u64,
    pub gap_hold_us: u64,
    /// Ceiling above which `local_receive - exchange_event` is treated as synthetic/replay skew.
    pub max_comparable_clock_skew_us: Option<u64>,
    /// Periodic maintenance interval for `AggregationEngine::cleanup_stale_data`.
    pub cleanup_interval_us: u64,
}

impl Default for FeedValidityConfig {
    fn default() -> Self {
        Self {
            stale_age_us: DEFAULT_FEED_STALE_AGE_US,
            fresh_age_us: DEFAULT_FEED_FRESH_AGE_US,
            silence_limit_us: DEFAULT_FEED_SILENCE_LIMIT_US,
            gap_hold_us: DEFAULT_FEED_GAP_HOLD_US,
            max_comparable_clock_skew_us: Some(DEFAULT_MAX_COMPARABLE_CLOCK_SKEW_US),
            cleanup_interval_us: DEFAULT_STALE_CLEANUP_INTERVAL_US,
        }
    }
}

/// Transition summary produced by a single [`crate::feed_validity::FeedValidityGate`] update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedTransitionOutcome {
    pub entered_stale: bool,
    pub entered_crossed: bool,
    pub entered_gapped: bool,
    pub recovered_valid: bool,
    pub should_cancel_open_orders: bool,
}

/// Point-in-time fault summary for Sentinel supervision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedValiditySummary {
    pub active_fault_count: usize,
    pub max_fault_duration_us: u64,
}

#[inline]
pub(crate) fn event_exchange_us(event: &MarketEvent) -> Option<Timestamp> {
    let (ts, fallback) = match event {
        MarketEvent::Snapshot(s) => (s.timestamps.exchange_event, s.timestamp),
        MarketEvent::Update(u) => (u.timestamps.exchange_event, u.timestamp),
        MarketEvent::Quote(q) => (q.timestamps.exchange_event, q.timestamp),
        MarketEvent::Trade(t) => (t.timestamps.exchange_event, 0),
        MarketEvent::Bar(_)
        | MarketEvent::Liquidation(_)
        | MarketEvent::Arbitrage(_)
        | MarketEvent::Disconnect { .. } => {
            return None;
        }
    };
    ts.map(|v| v.as_micros())
        .filter(|&v| v > 0)
        .or((fallback > 0).then_some(fallback))
}

#[inline]
pub(crate) fn market_event_key(event: &MarketEvent) -> Option<VenueSymbol> {
    let (venue, sym) = match event {
        MarketEvent::Snapshot(s) => (s.source_venue?, &s.symbol),
        MarketEvent::Update(u) => (u.source_venue?, &u.symbol),
        MarketEvent::Quote(q) => (q.source_venue?, &q.symbol),
        MarketEvent::Trade(t) => (t.source_venue?, &t.symbol),
        MarketEvent::Bar(b) => (b.source_venue?, &b.symbol),
        MarketEvent::Liquidation(_)
        | MarketEvent::Arbitrage(_)
        | MarketEvent::Disconnect { .. } => return None,
    };
    Some(VenueSymbol::new(venue, sym.clone()))
}
