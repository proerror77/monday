//! Configuration and state types for [`crate::feed_validity::FeedValidityGate`].

#![forbid(unsafe_code)]

use hft_core::{Timestamp, VenueId, VenueSymbol};
use ports::MarketEvent;
use rustc_hash::FxHashMap;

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
        | MarketEvent::TickerMeta(_)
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
        | MarketEvent::TickerMeta(_)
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
    pub(crate) external_fault_cleared_at_us: Timestamp,
}

impl VenueGapState {
    #[inline]
    pub(crate) fn merge(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(x), Some(y)) => Some(Self {
                external_fault_cleared_at_us: x
                    .external_fault_cleared_at_us
                    .max(y.external_fault_cleared_at_us),
                started_us: x.started_us.min(y.started_us),
                until_us: x.until_us.max(y.until_us),
                external_fault_latched: x.external_fault_latched || y.external_fault_latched,
            }),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        }
    }
}

// Preserve parent boundaries for slots first seen after a clear.
#[derive(Debug, Clone, Default)]
pub(crate) struct RecoveryWatermarks {
    pub(crate) latest_clear_us: Timestamp,
    pub(crate) venues: FxHashMap<VenueId, VenueGapState>,
    pub(crate) global: Option<VenueGapState>,
}

impl RecoveryWatermarks {
    #[inline]
    pub(crate) fn has_parent(&self) -> bool {
        self.global.is_some() || !self.venues.is_empty()
    }

    pub(crate) fn inherited(&self, venue: VenueId) -> Option<VenueGapState> {
        VenueGapState::merge(self.venues.get(&venue).copied(), self.global)
    }

    #[inline]
    pub(crate) fn should_drop(
        &self,
        event: &MarketEvent,
        recv: Timestamp,
        slots: &FxHashMap<VenueSymbol, SymbolFeedSlot>,
    ) -> bool {
        if self.latest_clear_us == 0
            || !matches!(
                event,
                MarketEvent::Snapshot(_) | MarketEvent::Update(_) | MarketEvent::Quote(_)
            )
        {
            return false;
        }
        // Only events older than some clear need a scope lookup.
        let time = MarketEventSignals::book_time(event, recv);
        if time >= self.latest_clear_us {
            return false;
        }
        if self
            .global
            .is_some_and(|g| time < g.external_fault_cleared_at_us)
        {
            return true;
        }
        market_event_key(event).is_some_and(|key| {
            self.venues
                .get(&key.venue)
                .is_some_and(|g| time < g.external_fault_cleared_at_us)
                || slots
                    .get(&key)
                    .is_some_and(|s| time < s.external_fault_cleared_at_us)
        })
    }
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
    pub(crate) external_fault_cleared_at_us: Timestamp,
    pub(crate) requires_book_seed: bool,
    pub(crate) has_book_seed: bool,
    external_hold_until_us: Timestamp,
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
    pub(crate) fn new_with_gap(requires_book_seed: bool, gap: Option<VenueGapState>) -> Self {
        let mut slot = Self::not_seeded(requires_book_seed);
        if let Some(gap) = gap {
            slot.state = FeedValidity::Gapped {
                until_us: gap.until_us,
            };
            slot.fault_started_us = Some(gap.started_us);
            slot.external_fault_latched = gap.external_fault_latched;
            slot.external_fault_cleared_at_us = gap.external_fault_cleared_at_us;
            if gap.external_fault_latched || gap.external_fault_cleared_at_us != 0 {
                slot.external_hold_until_us = gap.until_us;
            }
            slot.requires_book_seed = true;
        }
        slot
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
        self.external_hold_until_us = self.external_hold_until_us.max(until);
        self.enter_gap(now, until, out);
        if !was_latched {
            out.should_cancel_open_orders = true;
        }
    }

    #[inline]
    pub(crate) fn clear_external_fault(&mut self, now: Timestamp, parent_cleared: bool) -> bool {
        let was_latched = self.external_fault_latched;
        if !was_latched && !parent_cleared {
            return false;
        }
        self.external_fault_latched = false;
        self.external_fault_cleared_at_us = self.external_fault_cleared_at_us.max(now);
        self.reseeded_since_gap = false;
        self.has_book_seed = false;
        was_latched
    }

    #[inline]
    pub(crate) fn recover_valid(&mut self, venue_latched: bool, out: &mut FeedTransitionOutcome) {
        if self.external_fault_latched || venue_latched {
            return;
        }
        let was_valid = self.state.is_valid();
        self.state = FeedValidity::Valid;
        self.external_hold_until_us = 0;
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct MarketEventSignals {
    pub(crate) recv: Timestamp,
    pub(crate) crossed: bool,
    pub(crate) is_snapshot: bool,
    pub(crate) is_l2: bool,
    pub(crate) is_seed: bool,
    pub(crate) is_book: bool,
    pub(crate) is_live_bar: bool,
    pub(crate) is_warmup: bool,
    pub(crate) lag_us: Option<u64>,
    pub(crate) venue_latched: bool,
}

impl MarketEventSignals {
    #[inline]
    pub(crate) fn new(
        event: &MarketEvent,
        recv: Timestamp,
        crossed: bool,
        cfg: FeedValidityConfig,
        lag_us: Option<u64>,
        venue_latched: bool,
    ) -> Self {
        let is_snapshot = matches!(event, MarketEvent::Snapshot(_));
        let is_l2 = is_snapshot || matches!(event, MarketEvent::Update(_));
        let is_seed = is_snapshot || matches!(event, MarketEvent::Quote(_));
        let is_book = is_l2 || matches!(event, MarketEvent::Quote(_));
        let is_live_bar = matches!(
            event,
            MarketEvent::Bar(b)
                if b.timestamps.local_receive.is_some()
                    || (b.close_time > 0 && recv.saturating_sub(b.close_time) <= cfg.stale_age_us)
        );
        let is_warmup = matches!(event, MarketEvent::Bar(_)) && !is_live_bar;
        Self {
            recv,
            crossed,
            is_snapshot,
            is_l2,
            is_seed,
            is_book,
            is_live_bar,
            is_warmup,
            lag_us,
            venue_latched,
        }
    }

    #[inline]
    pub(crate) fn predates_recovery(&self, event: &MarketEvent, boundary: Timestamp) -> bool {
        self.recv < boundary
            || (boundary != 0 && self.is_book && Self::book_time(event, self.recv) < boundary)
    }

    // Neither a later dequeue nor an ahead-of-local exchange clock can refresh queued data.
    #[inline]
    pub(crate) fn book_time(event: &MarketEvent, recv: Timestamp) -> Timestamp {
        let local = event
            .timestamps()
            .and_then(|ts| ts.local_receive)
            .map_or(recv, |ts| ts.as_micros().min(recv));
        event_exchange_us(event).map_or(local, |ts| ts.min(local))
    }
}

impl SymbolFeedSlot {
    #[inline]
    pub(crate) fn apply_market_event(
        &mut self,
        cfg: FeedValidityConfig,
        sig: MarketEventSignals,
        out: &mut FeedTransitionOutcome,
    ) {
        let lag_stale = sig.lag_us.is_some_and(|l| l > cfg.stale_age_us);
        let latched = self.external_fault_latched || sig.venue_latched;
        if sig.is_book {
            self.requires_book_seed = true;
        }
        if sig.is_l2 {
            self.saw_l2_depth = true;
        }
        if !sig.is_warmup {
            self.last_event_recv_us = sig.recv;
        }
        let qualifies_seed = if self.saw_l2_depth {
            sig.is_snapshot
        } else {
            sig.is_seed
        };
        let fresh_lag_ok = !lag_stale && self.lag_meets_freshness(sig.lag_us, cfg.fresh_age_us);
        if qualifies_seed && !sig.crossed && !lag_stale && !latched {
            self.has_book_seed = true;
        }
        let seed_ready = !self.requires_book_seed || self.has_book_seed;
        let lag_fault = FeedValidity::Stale {
            since_us: sig.recv,
            reason: StaleReason::ArrivalLag,
        };

        // A crossed quote must not shorten an external gap's minimum hold.
        if sig.recv < self.external_hold_until_us
            && !matches!(self.state, FeedValidity::Gapped { .. })
        {
            self.state = FeedValidity::Gapped {
                until_us: self.external_hold_until_us,
            };
        }
        if sig.is_book && sig.crossed {
            self.reseeded_since_gap = false;
            if lag_stale {
                self.fresh_recovery_reason = Some(StaleReason::ArrivalLag);
            }
            self.enter_fault(FeedValidity::Crossed { since_us: sig.recv }, sig.recv, out);
            return;
        }
        match self.state {
            FeedValidity::NotSeeded | FeedValidity::Valid if lag_stale => {
                self.enter_fault(lag_fault, sig.recv, out);
            }
            FeedValidity::NotSeeded
                if !latched
                    && (qualifies_seed || (sig.is_live_bar && !self.requires_book_seed)) =>
            {
                self.recover_valid(sig.venue_latched, out);
            }
            FeedValidity::Stale { .. } if !latched && !sig.is_warmup && fresh_lag_ok => {
                if seed_ready && (sig.is_book || !self.requires_book_seed) {
                    self.recover_valid(sig.venue_latched, out);
                }
            }
            FeedValidity::Crossed { .. } if sig.is_book && !sig.crossed => {
                if lag_stale || !fresh_lag_ok {
                    let reason = if lag_stale {
                        StaleReason::ArrivalLag
                    } else {
                        self.fresh_recovery_reason
                            .unwrap_or(StaleReason::ArrivalLag)
                    };
                    self.enter_fault(
                        FeedValidity::Stale {
                            since_us: sig.recv,
                            reason,
                        },
                        sig.recv,
                        out,
                    );
                } else if !latched && seed_ready {
                    self.recover_valid(sig.venue_latched, out);
                }
            }
            FeedValidity::Gapped { until_us } => {
                if latched || lag_stale {
                    self.reseeded_since_gap = false;
                    if lag_stale {
                        self.fresh_recovery_reason = Some(StaleReason::ArrivalLag);
                    }
                } else if !self.lag_meets_freshness(sig.lag_us, cfg.fresh_age_us) {
                    if sig.is_book {
                        self.reseeded_since_gap = false;
                    }
                } else if qualifies_seed && !sig.crossed {
                    self.reseeded_since_gap = true;
                    self.fresh_recovery_reason = None;
                }
                if !latched && self.reseeded_since_gap && sig.recv >= until_us && fresh_lag_ok {
                    self.recover_valid(sig.venue_latched, out);
                }
            }
            _ => {}
        }
    }

    #[inline]
    pub(crate) fn evaluate_silence(
        &mut self,
        now: Timestamp,
        limit: u64,
        venue_latched: bool,
    ) -> bool {
        let silent =
            self.last_event_recv_us > 0 && now.saturating_sub(self.last_event_recv_us) > limit;
        let silence_fault = FeedValidity::Stale {
            since_us: now,
            reason: StaleReason::Silence,
        };
        let mut out = FeedTransitionOutcome::default();
        match self.state {
            FeedValidity::Valid if silent => self.enter_fault(silence_fault, now, &mut out),
            FeedValidity::Gapped { until_us }
                if !self.external_fault_latched
                    && !venue_latched
                    && self.reseeded_since_gap
                    && now >= until_us =>
            {
                if silent {
                    self.enter_fault(silence_fault, now, &mut out);
                } else if self.fresh_recovery_reason.is_none()
                    && (!self.requires_book_seed || self.has_book_seed)
                {
                    self.recover_valid(venue_latched, &mut out);
                }
            }
            _ => {}
        }
        out.entered_stale
    }
}
