//! Unified per-`(VenueId, Symbol)` market-feed validity gate.
//!
//! Tracks cold-start seeding, arrival-lag and silence staleness with hysteresis,
//! crossed orderbooks across snapshots/deltas/quotes, and bounded disconnect/gap
//! holds with O(1) healthy hot paths.

#![forbid(unsafe_code)]

use hft_core::{Symbol, Timestamp, VenueId, VenueSymbol};
use ports::{MarketEvent, OrderIntent};
use rustc_hash::FxHashMap;

pub const DEFAULT_FEED_STALE_AGE_US: u64 = 30_000_000;
pub const DEFAULT_FEED_FRESH_AGE_US: u64 = 2_000_000;
pub const DEFAULT_FEED_SILENCE_LIMIT_US: u64 = 30_000_000;
pub const DEFAULT_FEED_GAP_HOLD_US: u64 = 10_000_000;
pub const DEFAULT_MAX_COMPARABLE_CLOCK_SKEW_US: u64 = 86_400_000_000;
pub const DEFAULT_STALE_CLEANUP_INTERVAL_US: u64 = 1_000_000;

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedTransitionOutcome {
    pub entered_stale: bool,
    pub entered_crossed: bool,
    pub entered_gapped: bool,
    pub recovered_valid: bool,
    pub should_cancel_open_orders: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedValiditySummary {
    pub active_fault_count: usize,
    pub max_fault_duration_us: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct SymbolFeedSlot {
    state: FeedValidity,
    last_event_recv_us: Timestamp,
    fault_started_us: Option<Timestamp>,
    seen_valid: bool,
    invalid_since_seen_valid: bool,
    requote_due: bool,
    reseeded_since_gap: bool,
    requires_book_seed: bool,
}

impl SymbolFeedSlot {
    #[inline]
    fn not_seeded(requires_book_seed: bool) -> Self {
        Self {
            requires_book_seed,
            ..Self::default()
        }
    }

    #[inline]
    fn enter_fault(&mut self, next: FeedValidity, now: Timestamp, out: &mut FeedTransitionOutcome) {
        let same = std::mem::discriminant(&self.state) == std::mem::discriminant(&next);
        self.fault_started_us.get_or_insert(now);
        self.invalid_since_seen_valid |= self.seen_valid;
        self.requote_due = false;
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
    fn enter_gap(&mut self, now: Timestamp, until: Timestamp, out: &mut FeedTransitionOutcome) {
        self.reseeded_since_gap = false;
        let until_us = match self.state {
            FeedValidity::Gapped { until_us: prev } => prev.max(until),
            _ => until,
        };
        self.enter_fault(FeedValidity::Gapped { until_us }, now, out);
    }

    #[inline]
    fn recover_valid(&mut self, out: &mut FeedTransitionOutcome) {
        let was_valid = self.state.is_valid();
        self.state = FeedValidity::Valid;
        self.fault_started_us = None;
        self.seen_valid = true;
        self.invalid_since_seen_valid = false;
        self.reseeded_since_gap = false;
        if !was_valid {
            self.requote_due = true;
            out.recovered_valid = true;
        }
    }

    #[inline]
    fn deadline_us(&self, silence_limit_us: u64) -> Timestamp {
        match self.state {
            FeedValidity::Valid if self.last_event_recv_us > 0 => self
                .last_event_recv_us
                .saturating_add(silence_limit_us)
                .saturating_add(1),
            FeedValidity::Gapped { until_us } if self.reseeded_since_gap => until_us,
            _ => Timestamp::MAX,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FeedValidityGate {
    config: FeedValidityConfig,
    slots: FxHashMap<VenueSymbol, SymbolFeedSlot>,
    venue_gap_until: FxHashMap<VenueId, Timestamp>,
    active_fault_count: usize,
    not_seeded_count: usize,
    next_silence_deadline_us: Timestamp,
}

impl Default for FeedValidityGate {
    fn default() -> Self {
        Self::new(FeedValidityConfig::default())
    }
}

impl FeedValidityGate {
    pub fn new(config: FeedValidityConfig) -> Self {
        Self {
            config,
            slots: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            venue_gap_until: FxHashMap::with_capacity_and_hasher(8, Default::default()),
            active_fault_count: 0,
            not_seeded_count: 0,
            next_silence_deadline_us: Timestamp::MAX,
        }
    }

    #[inline]
    pub const fn config(&self) -> FeedValidityConfig {
        self.config
    }

    #[inline]
    fn state_weight(state: FeedValidity) -> (isize, isize) {
        match state {
            FeedValidity::Valid => (0, 0),
            FeedValidity::NotSeeded => (0, 1),
            _ => (1, 0),
        }
    }

    #[inline]
    fn record_delta(&mut self, before: Option<FeedValidity>, after: FeedValidity) {
        let (bf, bn) = before.map_or((0, 0), Self::state_weight);
        let (af, an) = Self::state_weight(after);
        self.active_fault_count = self.active_fault_count.saturating_add_signed(af - bf);
        self.not_seeded_count = self.not_seeded_count.saturating_add_signed(an - bn);
    }

    fn refresh_slot_counters(&mut self) {
        let limit = self.config.silence_limit_us;
        self.active_fault_count = 0;
        self.not_seeded_count = 0;
        self.next_silence_deadline_us = Timestamp::MAX;
        for slot in self.slots.values() {
            let (f, n) = Self::state_weight(slot.state);
            self.active_fault_count += f as usize;
            self.not_seeded_count += n as usize;
            self.next_silence_deadline_us =
                self.next_silence_deadline_us.min(slot.deadline_us(limit));
        }
    }

    pub fn register_symbol(&mut self, key: VenueSymbol) {
        if let std::collections::hash_map::Entry::Vacant(e) = self.slots.entry(key) {
            e.insert(SymbolFeedSlot::not_seeded(true));
            self.not_seeded_count += 1;
        }
    }

    #[inline]
    pub fn state(&self, key: &VenueSymbol) -> FeedValidity {
        self.slots
            .get(key)
            .map(|s| s.state)
            .or_else(|| {
                self.venue_gap_until
                    .get(&key.venue)
                    .map(|&until_us| FeedValidity::Gapped { until_us })
            })
            .unwrap_or(FeedValidity::NotSeeded)
    }

    #[inline]
    pub fn is_valid(&self, key: &VenueSymbol) -> bool {
        self.state(key).is_valid()
    }
    #[inline]
    pub fn is_faulted(&self, key: &VenueSymbol) -> bool {
        self.state(key).is_faulted()
    }
    #[inline]
    pub fn invalid_since_seen_valid(&self, key: &VenueSymbol) -> bool {
        self.slots
            .get(key)
            .is_some_and(|s| s.invalid_since_seen_valid)
    }
    #[inline]
    pub fn requote_due(&self, key: &VenueSymbol) -> bool {
        self.slots.get(key).is_some_and(|s| s.requote_due)
    }
    #[inline]
    pub fn take_requote_due(&mut self, key: &VenueSymbol) -> bool {
        self.slots
            .get_mut(key)
            .is_some_and(|s| std::mem::replace(&mut s.requote_due, false))
    }

    #[inline]
    pub fn is_faulted_for_order(&self, venue: Option<VenueId>, symbol: &Symbol) -> bool {
        if self.active_fault_count == 0 && self.venue_gap_until.is_empty() {
            return false;
        }
        match venue {
            Some(v) => self.is_faulted(&VenueSymbol::new(v, symbol.clone())),
            None => self
                .slots
                .iter()
                .any(|(k, s)| &k.symbol == symbol && s.state.is_faulted()),
        }
    }

    pub fn summary(&self, now_us: Timestamp) -> FeedValiditySummary {
        if self.active_fault_count == 0 {
            return FeedValiditySummary::default();
        }
        let mut summary = FeedValiditySummary::default();
        for slot in self.slots.values().filter(|s| s.state.is_faulted()) {
            summary.active_fault_count += 1;
            if let Some(started) = slot.fault_started_us {
                summary.max_fault_duration_us = summary
                    .max_fault_duration_us
                    .max(now_us.saturating_sub(started));
            }
        }
        summary
    }

    #[inline]
    pub fn should_suppress_dispatch(&self, event: &MarketEvent) -> bool {
        if self.active_fault_count == 0
            && self.not_seeded_count == 0
            && self.venue_gap_until.is_empty()
        {
            return false;
        }
        match event {
            MarketEvent::Disconnect { .. } | MarketEvent::Arbitrage(_) => false,
            MarketEvent::Bar(bar) if bar.timestamps.local_receive.is_none() => bar
                .source_venue
                .is_some_and(|v| self.is_faulted(&VenueSymbol::new(v, bar.symbol.clone()))),
            _ => market_event_key(event).is_some_and(|key| match self.slots.get(&key) {
                Some(s) if s.state.is_faulted() => true,
                Some(s) if !s.state.is_valid() && s.requires_book_seed => true,
                None if self.venue_gap_until.contains_key(&key.venue) => true,
                _ => false,
            }),
        }
    }

    pub fn should_suppress_intent(&self, intent: &OrderIntent) -> bool {
        let Some(venue) = intent.target_venue else {
            return self.active_fault_count > 0
                && self
                    .slots
                    .iter()
                    .any(|(k, s)| k.symbol == intent.symbol && s.state.is_faulted());
        };
        match self
            .slots
            .get(&VenueSymbol::new(venue, intent.symbol.clone()))
        {
            Some(slot) => !slot.state.is_valid(),
            None => {
                self.venue_gap_until.contains_key(&venue)
                    || self.slots.keys().any(|k| k.venue == venue)
            }
        }
    }

    #[inline]
    fn comparable_arrival_lag_us(&self, event: &MarketEvent, recv_us: Timestamp) -> Option<u64> {
        let lag = recv_us.saturating_sub(event_exchange_us(event)?);
        let skewed = self
            .config
            .max_comparable_clock_skew_us
            .is_some_and(|cap| lag > cap);
        (!skewed).then_some(lag)
    }

    pub fn on_crossed_quote(&mut self, key: VenueSymbol, recv: Timestamp) -> FeedTransitionOutcome {
        let mut out = FeedTransitionOutcome::default();
        let before = self.slots.get(&key).map(|s| s.state);
        let after = {
            let slot = self.slots.entry(key).or_default();
            slot.requires_book_seed = true;
            slot.last_event_recv_us = recv;
            slot.reseeded_since_gap = false;
            slot.enter_fault(FeedValidity::Crossed { since_us: recv }, recv, &mut out);
            slot.state
        };
        self.record_delta(before, after);
        out
    }

    pub fn on_disconnect(
        &mut self,
        source_venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        now: Timestamp,
    ) -> FeedTransitionOutcome {
        let until = now.saturating_add(self.config.gap_hold_us);
        let mut out = FeedTransitionOutcome::default();
        if let (Some(venue), Some(sym)) = (source_venue, symbol) {
            let key = VenueSymbol::new(venue, sym.clone());
            let before = self.slots.get(&key).map(|s| s.state);
            let after = {
                let slot = self.slots.entry(key).or_default();
                slot.requires_book_seed = true;
                slot.enter_gap(now, until, &mut out);
                slot.state
            };
            self.record_delta(before, after);
            return out;
        }
        if let Some(venue) = source_venue {
            self.venue_gap_until
                .entry(venue)
                .and_modify(|prev| *prev = (*prev).max(until))
                .or_insert(until);
        }
        let mut matched = false;
        for (key, slot) in &mut self.slots {
            if source_venue.is_none_or(|v| key.venue == v)
                && symbol.is_none_or(|s| &key.symbol == s)
            {
                matched = true;
                slot.enter_gap(now, until, &mut out);
            }
        }
        self.refresh_slot_counters();
        if !matched && source_venue.is_some() {
            out.entered_gapped = true;
            out.should_cancel_open_orders = true;
        }
        out
    }

    pub fn on_market_event(
        &mut self,
        event: &MarketEvent,
        recv: Timestamp,
        crossed: bool,
    ) -> FeedTransitionOutcome {
        if let MarketEvent::Disconnect {
            source_venue,
            symbol,
            ..
        } = event
        {
            return self.on_disconnect(*source_venue, symbol.as_ref(), recv);
        }
        let mut out = FeedTransitionOutcome::default();
        let Some(key) = market_event_key(event) else {
            return out;
        };
        let cfg = self.config;
        let is_seed = matches!(event, MarketEvent::Snapshot(_) | MarketEvent::Quote(_));
        let is_book = is_seed || matches!(event, MarketEvent::Update(_));
        let is_live_bar = matches!(
            event,
            MarketEvent::Bar(b)
                if b.timestamps.local_receive.is_some()
                    || (b.close_time > 0 && recv.saturating_sub(b.close_time) <= cfg.stale_age_us)
        );
        let is_warmup = matches!(event, MarketEvent::Bar(_)) && !is_live_bar;
        let lag_us = self.comparable_arrival_lag_us(event, recv);
        let v_gap = self.venue_gap_until.get(&key.venue).copied();

        let (before, after, deadline) = {
            let (before, slot) = if let Some(existing) = self.slots.get_mut(&key) {
                (Some(existing.state), existing)
            } else {
                let mut init = SymbolFeedSlot::not_seeded(is_book);
                if let Some(until_us) = v_gap {
                    init.state = FeedValidity::Gapped { until_us };
                    init.fault_started_us = Some(recv);
                    init.requires_book_seed = true;
                }
                (None, self.slots.entry(key.clone()).or_insert(init))
            };
            if is_book {
                slot.requires_book_seed = true;
            }
            if !is_warmup {
                slot.last_event_recv_us = recv;
            }
            if is_book && crossed {
                slot.reseeded_since_gap = false;
                slot.enter_fault(FeedValidity::Crossed { since_us: recv }, recv, &mut out);
            } else {
                let lag_stale = lag_us.is_some_and(|l| l > cfg.stale_age_us);
                let lag_fault = FeedValidity::Stale {
                    since_us: recv,
                    reason: StaleReason::ArrivalLag,
                };
                match slot.state {
                    FeedValidity::NotSeeded | FeedValidity::Valid if lag_stale => {
                        slot.enter_fault(lag_fault, recv, &mut out);
                    }
                    FeedValidity::NotSeeded
                        if is_seed || (is_live_bar && !slot.requires_book_seed) =>
                    {
                        slot.recover_valid(&mut out);
                    }
                    FeedValidity::Stale { reason, .. } if !lag_stale && !is_warmup => {
                        let ok = match reason {
                            StaleReason::ArrivalLag => lag_us.is_some_and(|l| l < cfg.fresh_age_us),
                            StaleReason::Silence => lag_us.is_none_or(|l| l < cfg.fresh_age_us),
                        };
                        if ok && (is_book || !slot.requires_book_seed) {
                            slot.recover_valid(&mut out);
                        }
                    }
                    FeedValidity::Crossed { .. } if is_book && !crossed => {
                        if lag_stale {
                            slot.enter_fault(lag_fault, recv, &mut out);
                        } else {
                            slot.recover_valid(&mut out);
                        }
                    }
                    FeedValidity::Gapped { until_us } => {
                        slot.reseeded_since_gap |= is_seed && !crossed;
                        if slot.reseeded_since_gap && recv >= until_us {
                            if lag_stale {
                                slot.enter_fault(lag_fault, recv, &mut out);
                            } else {
                                slot.recover_valid(&mut out);
                            }
                        }
                    }
                    _ => {}
                }
            }
            (before, slot.state, slot.deadline_us(cfg.silence_limit_us))
        };

        self.record_delta(before, after);
        self.next_silence_deadline_us = self.next_silence_deadline_us.min(deadline);
        if after.is_valid()
            && self
                .venue_gap_until
                .get(&key.venue)
                .is_some_and(|&u| recv >= u)
        {
            self.venue_gap_until.remove(&key.venue);
        }
        out
    }

    pub fn evaluate_silence(&mut self, now: Timestamp, newly_stale: &mut Vec<VenueSymbol>) {
        newly_stale.clear();
        if now < self.next_silence_deadline_us {
            return;
        }
        let limit = self.config.silence_limit_us;
        let silence_fault = FeedValidity::Stale {
            since_us: now,
            reason: StaleReason::Silence,
        };
        for (key, slot) in &mut self.slots {
            let silent =
                slot.last_event_recv_us > 0 && now.saturating_sub(slot.last_event_recv_us) > limit;
            let mut out = FeedTransitionOutcome::default();
            match slot.state {
                FeedValidity::Valid if silent => slot.enter_fault(silence_fault, now, &mut out),
                FeedValidity::Gapped { until_us } if slot.reseeded_since_gap && now >= until_us => {
                    if silent {
                        slot.enter_fault(silence_fault, now, &mut out);
                    } else {
                        slot.recover_valid(&mut out);
                    }
                }
                _ => {}
            }
            if out.entered_stale {
                newly_stale.push(key.clone());
            }
        }
        self.refresh_slot_counters();
    }
}

#[inline]
fn event_exchange_us(event: &MarketEvent) -> Option<Timestamp> {
    let (ts, fallback) = match event {
        MarketEvent::Snapshot(s) => (s.timestamps.exchange_event, s.timestamp),
        MarketEvent::Update(u) => (u.timestamps.exchange_event, u.timestamp),
        MarketEvent::Quote(q) => (q.timestamps.exchange_event, q.timestamp),
        MarketEvent::Trade(t) => (t.timestamps.exchange_event, 0),
        MarketEvent::Bar(_) | MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => {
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
        MarketEvent::Arbitrage(_) | MarketEvent::Disconnect { .. } => return None,
    };
    Some(VenueSymbol::new(venue, sym.clone()))
}
