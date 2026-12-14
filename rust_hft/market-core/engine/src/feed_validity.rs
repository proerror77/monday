//! Unified per-`(VenueId, Symbol)` market-feed validity gate.
//!
//! Tracks cold-start seeding, arrival-lag and silence staleness with hysteresis,
//! crossed orderbooks across snapshots/deltas/quotes, and bounded disconnect/gap
//! holds with O(1) healthy hot paths.

#![forbid(unsafe_code)]

pub(crate) use crate::feed_validity_types::market_event_key;
use crate::feed_validity_types::{
    event_exchange_us, MarketEventSignals, SymbolFeedSlot, VenueGapState,
};
pub use crate::feed_validity_types::{
    FeedTransitionOutcome, FeedValidity, FeedValidityConfig, FeedValiditySummary, StaleReason,
    DEFAULT_FEED_FRESH_AGE_US, DEFAULT_FEED_GAP_HOLD_US, DEFAULT_FEED_SILENCE_LIMIT_US,
    DEFAULT_FEED_STALE_AGE_US, DEFAULT_MAX_COMPARABLE_CLOCK_SKEW_US,
    DEFAULT_STALE_CLEANUP_INTERVAL_US,
};

use hft_core::{Symbol, Timestamp, VenueId, VenueSymbol};
use ports::{MarketEvent, OrderIntent};
use rustc_hash::FxHashMap;

#[derive(Debug, Clone)]
pub struct FeedValidityGate {
    config: FeedValidityConfig,
    slots: FxHashMap<VenueSymbol, SymbolFeedSlot>,
    venue_gaps: FxHashMap<VenueId, VenueGapState>,
    global_external_fault: Option<VenueGapState>,
    // Persist recovery boundaries for slots first observed after a scope has recovered.
    venue_recovery: FxHashMap<VenueId, VenueGapState>,
    global_recovery: Option<VenueGapState>,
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
            venue_gaps: FxHashMap::with_capacity_and_hasher(8, Default::default()),
            global_external_fault: None,
            venue_recovery: FxHashMap::default(),
            global_recovery: None,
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
    fn record_delta(&mut self, before: Option<FeedValidity>, after: FeedValidity) {
        let (bf, bn) = before.map_or((0, 0), FeedValidity::state_weight);
        let (af, an) = after.state_weight();
        self.active_fault_count = self.active_fault_count.saturating_add_signed(af - bf);
        self.not_seeded_count = self.not_seeded_count.saturating_add_signed(an - bn);
    }

    fn refresh_slot_counters(&mut self) {
        let limit = self.config.silence_limit_us;
        self.active_fault_count = 0;
        self.not_seeded_count = 0;
        self.next_silence_deadline_us = Timestamp::MAX;
        for slot in self.slots.values() {
            let (f, n) = slot.state.state_weight();
            self.active_fault_count += f as usize;
            self.not_seeded_count += n as usize;
            self.next_silence_deadline_us =
                self.next_silence_deadline_us.min(slot.deadline_us(limit));
        }
    }

    #[inline]
    fn effective_venue_gap(&self, venue: VenueId) -> Option<VenueGapState> {
        VenueGapState::merge(
            self.venue_gaps.get(&venue).copied(),
            self.global_external_fault,
        )
    }

    #[inline]
    fn is_venue_externally_latched(&self, venue: VenueId) -> bool {
        self.global_external_fault.is_some()
            || (!self.venue_gaps.is_empty()
                && self
                    .venue_gaps
                    .get(&venue)
                    .is_some_and(|g| g.external_fault_latched))
    }

    #[inline]
    fn any_venue_externally_latched(&self) -> bool {
        self.global_external_fault.is_some()
            || self.venue_gaps.values().any(|g| g.external_fault_latched)
    }

    #[inline]
    fn slot_for_key_mut(
        &mut self,
        key: VenueSymbol,
        requires_book_seed: bool,
    ) -> (Option<FeedValidity>, &mut SymbolFeedSlot) {
        use std::collections::hash_map::Entry;
        match self.slots.entry(key) {
            Entry::Occupied(entry) => {
                let slot = entry.into_mut();
                (Some(slot.state), slot)
            }
            Entry::Vacant(entry) => {
                let venue = &entry.key().venue;
                let gap = VenueGapState::merge(
                    self.venue_gaps.get(venue).copied(),
                    self.global_external_fault,
                );
                let recovery = VenueGapState::merge(
                    self.venue_recovery.get(venue).copied(),
                    self.global_recovery,
                );
                let slot = SymbolFeedSlot::new_with_gap(
                    requires_book_seed,
                    VenueGapState::merge(gap, recovery),
                );
                (None, entry.insert(slot))
            }
        }
    }

    pub fn register_symbol(&mut self, key: VenueSymbol) {
        let (before, slot) = self.slot_for_key_mut(key, true);
        if before.is_none() {
            let state = slot.state;
            self.record_delta(None, state);
        }
    }

    #[inline]
    pub fn state(&self, key: &VenueSymbol) -> FeedValidity {
        let gap = (!self.venue_gaps.is_empty() || self.global_external_fault.is_some())
            .then(|| self.effective_venue_gap(key.venue))
            .flatten();
        match self.slots.get(key) {
            Some(s) => {
                if let Some(g) = gap.filter(|g| g.external_fault_latched) {
                    if !s.state.is_faulted() {
                        return FeedValidity::Gapped {
                            until_us: g.until_us,
                        };
                    }
                }
                s.state
            }
            None => gap
                .or(self.global_recovery)
                .or_else(|| self.venue_recovery.get(&key.venue).copied())
                .map_or(FeedValidity::NotSeeded, |g| FeedValidity::Gapped {
                    until_us: g.until_us,
                }),
        }
    }

    #[inline]
    pub fn is_valid(&self, key: &VenueSymbol) -> bool {
        self.state(key).is_valid()
    }

    #[inline]
    pub fn is_faulted(&self, key: &VenueSymbol) -> bool {
        self.state(key).is_faulted()
    }

    /// Returns true if a slot, venue-wide, or global external fault latch is active for `key`.
    #[inline]
    pub fn is_external_fault_latched(&self, key: &VenueSymbol) -> bool {
        self.is_venue_externally_latched(key.venue)
            || self
                .slots
                .get(key)
                .is_some_and(|s| s.external_fault_latched)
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
        if self.active_fault_count == 0
            && self.venue_gaps.is_empty()
            && self.global_external_fault.is_none()
            && self.global_recovery.is_none()
            && self.venue_recovery.is_empty()
        {
            return false;
        }
        if self.global_external_fault.is_some() {
            return true;
        }
        match venue {
            Some(v) => self.is_faulted(&VenueSymbol::new(v, symbol.clone())),
            None => {
                self.any_venue_externally_latched()
                    || self.slots.iter().any(|(k, s)| {
                        &k.symbol == symbol && (s.state.is_faulted() || s.external_fault_latched)
                    })
            }
        }
    }

    pub fn active_fault_snapshot(&self) -> (usize, Option<Timestamp>) {
        if self.active_fault_count == 0
            && self.venue_gaps.is_empty()
            && self.global_external_fault.is_none()
        {
            return (0, None);
        }
        let mut count = 0usize;
        let mut oldest: Option<Timestamp> = None;
        for slot in self.slots.values().filter(|s| s.state.is_faulted()) {
            count += 1;
            if let Some(started) = slot.fault_started_us {
                oldest = Some(oldest.map_or(started, |prev| prev.min(started)));
            }
        }
        for (&venue, gap) in &self.venue_gaps {
            let has_faulted_slot = self
                .slots
                .iter()
                .any(|(k, s)| k.venue == venue && s.state.is_faulted());
            if !has_faulted_slot {
                count += 1;
            }
            oldest = Some(oldest.map_or(gap.started_us, |prev| prev.min(gap.started_us)));
        }
        if let Some(global) = self.global_external_fault {
            if count == 0 {
                count = 1;
            }
            oldest = Some(oldest.map_or(global.started_us, |prev| prev.min(global.started_us)));
        }
        (count, oldest)
    }

    pub fn summary(&self, now_us: Timestamp) -> FeedValiditySummary {
        let (active_fault_count, oldest) = self.active_fault_snapshot();
        FeedValiditySummary {
            active_fault_count,
            max_fault_duration_us: oldest.map_or(0, |started| now_us.saturating_sub(started)),
        }
    }

    #[inline]
    pub fn should_suppress_dispatch(&self, event: &MarketEvent) -> bool {
        if self.active_fault_count == 0
            && self.not_seeded_count == 0
            && self.venue_gaps.is_empty()
            && self.global_external_fault.is_none()
            && self.global_recovery.is_none()
            && self.venue_recovery.is_empty()
        {
            return false;
        }
        match event {
            MarketEvent::Disconnect { .. }
            | MarketEvent::Arbitrage(_)
            | MarketEvent::Liquidation(_) => false,
            MarketEvent::Bar(bar) if bar.timestamps.local_receive.is_none() => bar
                .source_venue
                .is_some_and(|v| self.is_faulted(&VenueSymbol::new(v, bar.symbol.clone()))),
            _ => market_event_key(event).is_some_and(|key| {
                self.is_external_fault_latched(&key)
                    || match self.slots.get(&key) {
                        Some(s) if s.state.is_faulted() => true,
                        Some(s) if !s.state.is_valid() && s.requires_book_seed => true,
                        None => self.is_faulted(&key),
                        _ => false,
                    }
            }),
        }
    }

    pub fn should_suppress_intent(&self, intent: &OrderIntent) -> bool {
        if self.global_external_fault.is_some() {
            return true;
        }
        let Some(venue) = intent.target_venue else {
            return (self.active_fault_count > 0 || !self.venue_gaps.is_empty())
                && (self.any_venue_externally_latched()
                    || self.slots.iter().any(|(k, s)| {
                        k.symbol == intent.symbol
                            && (s.state.is_faulted() || s.external_fault_latched)
                    }));
        };
        if self.is_venue_externally_latched(venue) {
            return true;
        }
        match self
            .slots
            .get(&VenueSymbol::new(venue, intent.symbol.clone()))
        {
            Some(slot) => !slot.state.is_valid() || slot.external_fault_latched,
            None => {
                self.global_recovery.is_some()
                    || self.venue_gaps.contains_key(&venue)
                    || self.venue_recovery.contains_key(&venue)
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
        let (before, after) = {
            let (before, slot) = self.slot_for_key_mut(key, true);
            slot.requires_book_seed = true;
            slot.last_event_recv_us = recv;
            slot.reseeded_since_gap = false;
            slot.enter_fault(FeedValidity::Crossed { since_us: recv }, recv, &mut out);
            (before, slot.state)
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
        self.enter_gap_scope(source_venue, symbol, now, false)
    }

    /// Trips a fail-closed external/on-chain fault latch (`Gapped` + protective cancel-all).
    ///
    /// Unlike [`Self::on_disconnect`], normal market snapshots or quotes cannot auto-recover
    /// affected symbol(s) even after `gap_hold_us` elapses; callers must explicitly invoke
    /// [`Self::clear_external_fault`] after resync and state verification succeed, followed by
    /// a valid post-resync market seed.
    pub fn trip_external_fault(
        &mut self,
        source_venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        now: Timestamp,
    ) -> FeedTransitionOutcome {
        self.enter_gap_scope(source_venue, symbol, now, true)
    }

    fn enter_gap_scope(
        &mut self,
        source_venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        now: Timestamp,
        latch_external: bool,
    ) -> FeedTransitionOutcome {
        let until = now.saturating_add(self.config.gap_hold_us);
        let mut out = FeedTransitionOutcome::default();
        let scoped_symbol = symbol.filter(|s| !s.as_str().is_empty());
        if let (Some(venue), Some(sym)) = (source_venue, scoped_symbol) {
            let key = VenueSymbol::new(venue, sym.clone());
            let (before, after) = {
                let (before, slot) = self.slot_for_key_mut(key, true);
                slot.requires_book_seed = true;
                if latch_external {
                    slot.enter_external_fault(now, until, &mut out);
                } else {
                    slot.enter_gap(now, until, &mut out);
                }
                (before, slot.state)
            };
            self.record_delta(before, after);
            return out;
        }
        let mut newly_latched_venue = false;
        if let Some(venue) = source_venue {
            self.venue_gaps
                .entry(venue)
                .and_modify(|prev| {
                    prev.until_us = prev.until_us.max(until);
                    if latch_external && !prev.external_fault_latched {
                        prev.external_fault_latched = true;
                        newly_latched_venue = true;
                    }
                })
                .or_insert_with(|| {
                    newly_latched_venue = latch_external;
                    VenueGapState {
                        external_fault_cleared_at_us: 0,
                        started_us: now,
                        until_us: until,
                        external_fault_latched: latch_external,
                    }
                });
        } else if latch_external && scoped_symbol.is_none() {
            newly_latched_venue = self.global_external_fault.is_none();
            self.global_external_fault = VenueGapState::merge(
                self.global_external_fault,
                Some(VenueGapState {
                    external_fault_cleared_at_us: 0,
                    started_us: now,
                    until_us: until,
                    external_fault_latched: true,
                }),
            );
        }
        let mut matched = false;
        for (key, slot) in &mut self.slots {
            if source_venue.is_none_or(|v| key.venue == v)
                && scoped_symbol.is_none_or(|s| &key.symbol == s)
            {
                matched = true;
                if latch_external {
                    slot.requires_book_seed = true;
                    slot.enter_external_fault(now, until, &mut out);
                } else {
                    slot.enter_gap(now, until, &mut out);
                }
            }
        }
        self.refresh_slot_counters();
        if (!matched && source_venue.is_some()) || newly_latched_venue {
            out.entered_gapped |= !matched;
            out.should_cancel_open_orders = true;
        }
        out
    }

    /// Clears an active external/on-chain fault latch once resync and state verification have
    /// completed. Resets `reseeded_since_gap` and `has_book_seed` so recovery requires a fresh
    /// valid post-resync market seed and still respects `gap_hold_us`.
    pub fn clear_external_fault(
        &mut self,
        source_venue: Option<VenueId>,
        symbol: Option<&Symbol>,
        now: Timestamp,
    ) -> usize {
        let mut cleared = 0;
        let clear_global = source_venue.is_none() && symbol.is_none();
        let global_active = clear_global && self.global_external_fault.is_some();
        for (key, slot) in &mut self.slots {
            if source_venue.is_some_and(|v| key.venue != v)
                || symbol.is_some_and(|s| &key.symbol != s)
            {
                continue;
            }
            // A narrower clear may already have reset this slot under a wider latch.
            let parent_cleared = global_active
                || (symbol.is_none()
                    && self
                        .venue_gaps
                        .get(&key.venue)
                        .is_some_and(|g| g.external_fault_latched));
            cleared += usize::from(slot.clear_external_fault(now, parent_cleared));
        }
        if symbol.is_none() {
            if clear_global {
                if let Some(mut gap) = self.global_external_fault.take() {
                    gap.external_fault_latched = false;
                    gap.external_fault_cleared_at_us = now;
                    self.global_recovery = Some(gap);
                    cleared += 1;
                }
            }
            for (&venue, gap) in &mut self.venue_gaps {
                if source_venue.is_none_or(|v| venue == v) && gap.external_fault_latched {
                    gap.external_fault_latched = false;
                    gap.external_fault_cleared_at_us = now;
                    self.venue_recovery.insert(venue, *gap);
                    cleared += 1;
                }
            }
        }
        self.refresh_slot_counters();
        cleared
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
        let sig = MarketEventSignals::new(
            event,
            recv,
            crossed,
            cfg,
            self.comparable_arrival_lag_us(event, recv),
            self.is_venue_externally_latched(key.venue),
        );
        let (before, after, deadline) = {
            let (before, slot) = self.slot_for_key_mut(key.clone(), sig.is_book);
            if !sig.predates_recovery(event, slot.external_fault_cleared_at_us) {
                slot.apply_market_event(cfg, sig, &mut out);
            }
            (before, slot.state, slot.deadline_us(cfg.silence_limit_us))
        };

        self.record_delta(before, after);
        self.next_silence_deadline_us = self.next_silence_deadline_us.min(deadline);
        if after.is_valid()
            && !self.venue_gaps.is_empty()
            && self
                .venue_gaps
                .get(&key.venue)
                .is_some_and(|gap| !gap.external_fault_latched && recv >= gap.until_us)
        {
            self.venue_gaps.remove(&key.venue);
        }
        out
    }

    pub fn evaluate_silence(&mut self, now: Timestamp, newly_stale: &mut Vec<VenueSymbol>) {
        newly_stale.clear();
        if now < self.next_silence_deadline_us {
            return;
        }
        let limit = self.config.silence_limit_us;
        let global_latched = self.global_external_fault.is_some();
        for (key, slot) in &mut self.slots {
            let venue_latched = global_latched
                || self
                    .venue_gaps
                    .get(&key.venue)
                    .is_some_and(|g| g.external_fault_latched);
            if slot.evaluate_silence(now, limit, venue_latched) {
                newly_stale.push(key.clone());
            }
        }
        if !self.venue_gaps.is_empty() {
            let slots = &self.slots;
            self.venue_gaps.retain(|&venue, gap| {
                if gap.external_fault_latched || now < gap.until_us {
                    return true;
                }
                let has_valid = slots
                    .iter()
                    .any(|(k, s)| k.venue == venue && s.state.is_valid());
                let has_gapped = slots.iter().any(|(k, s)| {
                    k.venue == venue && matches!(s.state, FeedValidity::Gapped { .. })
                });
                !(has_valid && !has_gapped)
            });
        }
        self.refresh_slot_counters();
    }
}
