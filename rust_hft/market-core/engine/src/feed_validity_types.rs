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

    #[inline]
    pub(crate) const fn state_weight(self) -> (isize, isize) {
        match self {
            Self::Valid => (0, 0),
            Self::NotSeeded => (0, 1),
            _ => (1, 0),
        }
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct VenueGapState {
    pub(crate) started_us: Timestamp,
    pub(crate) until_us: Timestamp,
    pub(crate) external_fault_latched: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SymbolFeedSlot {
    pub(crate) state: FeedValidity,
    pub(crate) last_event_recv_us: Timestamp,
    pub(crate) fault_started_us: Option<Timestamp>,
    pub(crate) seen_valid: bool,
    pub(crate) invalid_since_seen_valid: bool,
    pub(crate) requote_due: bool,
    pub(crate) reseeded_since_gap: bool,
    pub(crate) external_fault_latched: bool,
    pub(crate) requires_book_seed: bool,
    pub(crate) has_book_seed: bool,
    pub(crate) saw_l2_depth: bool,
    pub(crate) fresh_recovery_reason: Option<StaleReason>,
}

impl SymbolFeedSlot {
    #[inline]
    pub(crate) fn not_seeded(requires_book_seed: bool) -> Self {
        Self {
            requires_book_seed,
            ..Self::default()
        }
    }

    #[inline]
    pub(crate) fn lag_meets_freshness(&self, lag_us: Option<u64>, fresh_age_us: u64) -> bool {
        match self.fresh_recovery_reason {
            None => true,
            Some(StaleReason::ArrivalLag) => lag_us.is_some_and(|l| l < fresh_age_us),
            Some(StaleReason::Silence) => lag_us.is_none_or(|l| l < fresh_age_us),
        }
    }

    #[inline]
    pub(crate) fn enter_fault(
        &mut self,
        next: FeedValidity,
        now: Timestamp,
        out: &mut FeedTransitionOutcome,
    ) {
        let same = std::mem::discriminant(&self.state) == std::mem::discriminant(&next);
        self.fault_started_us.get_or_insert(now);
        self.invalid_since_seen_valid |= self.seen_valid;
        self.requote_due = false;
        if let FeedValidity::Stale { reason, .. } = next {
            self.fresh_recovery_reason = Some(reason);
        }
        self.state = next;
        if !same {
            match next {
                FeedValidity::Stale { .. } => out.entered_stale = true,
                FeedValidity::Crossed { .. } => out.entered_crossed = true,
                FeedValidity::Gapped { .. } => out.entered_gapped = true,
                FeedValidity::NotSeeded | FeedValidity::Valid => {}
            }
            out.should_cancel_open_orders = true;
        }
    }

    #[inline]
    pub(crate) fn enter_gap(
        &mut self,
        now: Timestamp,
        until: Timestamp,
        out: &mut FeedTransitionOutcome,
    ) {
        self.reseeded_since_gap = false;
        let until_us = match self.state {
            FeedValidity::Gapped { until_us: prev } => prev.max(until),
            _ => until,
        };
        self.enter_fault(FeedValidity::Gapped { until_us }, now, out);
    }

    #[inline]
    pub(crate) fn enter_external_fault(
        &mut self,
        now: Timestamp,
        until: Timestamp,
        out: &mut FeedTransitionOutcome,
    ) {
        let was_latched = self.external_fault_latched;
        self.external_fault_latched = true;
        self.enter_gap(now, until, out);
        if !was_latched {
            out.should_cancel_open_orders = true;
        }
    }

    #[inline]
    pub(crate) fn clear_external_fault(&mut self) -> bool {
        if !self.external_fault_latched {
            return false;
        }
        self.external_fault_latched = false;
        self.reseeded_since_gap = false;
        self.has_book_seed = false;
        true
    }

    #[inline]
    pub(crate) fn recover_valid(&mut self, out: &mut FeedTransitionOutcome) {
        if self.external_fault_latched {
            return;
        }
        let was_valid = self.state.is_valid();
        self.state = FeedValidity::Valid;
        self.fault_started_us = None;
        self.seen_valid = true;
        self.invalid_since_seen_valid = false;
        self.reseeded_since_gap = false;
        self.fresh_recovery_reason = None;
        if !was_valid {
            self.requote_due = true;
            out.recovered_valid = true;
        }
    }

    #[inline]
    pub(crate) fn deadline_us(&self, silence_limit_us: u64) -> Timestamp {
        match self.state {
            FeedValidity::Valid if self.last_event_recv_us > 0 => self
                .last_event_recv_us
                .saturating_add(silence_limit_us)
                .saturating_add(1),
            FeedValidity::Gapped { until_us }
                if self.reseeded_since_gap && !self.external_fault_latched =>
            {
                until_us
            }
            _ => Timestamp::MAX,
        }
    }
}
