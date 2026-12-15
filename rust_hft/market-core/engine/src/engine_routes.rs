//! Registration-ordered strategy subscriptions shared by live and replay.

use crate::Engine;
use hft_core::VenueId;
use ports::{Strategy, VenueScope};
use rustc_hash::FxHashMap;

#[derive(Default)]
pub(super) struct StrategyRoutes {
    all: Vec<usize>,
    broadcast: Vec<usize>,
    by_venue: FxHashMap<VenueId, Vec<usize>>,
}

impl StrategyRoutes {
    // Append in registration order. A new venue inherits all earlier broadcast listeners.
    pub(super) fn append(&mut self, idx: usize, venue: Option<VenueId>, strategy: &dyn Strategy) {
        self.all.push(idx);
        if let Some(id) = venue.filter(|_| strategy.venue_scope() == VenueScope::Single) {
            self.by_venue
                .entry(id)
                .or_insert_with(|| self.broadcast.clone())
                .push(idx);
        } else {
            self.broadcast.push(idx);
            for recipients in self.by_venue.values_mut() {
                recipients.push(idx);
            }
        }
    }

    #[inline]
    pub(super) fn subscribers(&self, venue: Option<VenueId>) -> &[usize] {
        match venue {
            None => &self.all,
            Some(id) => self.by_venue.get(&id).unwrap_or(&self.broadcast),
        }
    }
}

impl Engine {
    // Venue scope is registration metadata, like instance ID and clock interval.
    // A mutable strategy borrow invalidates the index before it can change that metadata.
    #[inline]
    pub(super) fn refresh_routes(&mut self) {
        if self.routes_dirty {
            self.rebuild_routes();
        }
    }

    pub(super) fn rebuild_routes(&mut self) {
        let mut routes = StrategyRoutes::default();
        for (idx, strategy) in self.strategies.iter().enumerate() {
            if !self.disabled_strategy_indices.contains(&idx) {
                let venue = self
                    .strategy_venue_mapping
                    .get(&self.strategy_instance_ids[idx])
                    .copied();
                routes.append(idx, venue, strategy.as_ref());
            }
        }
        self.routes = routes;
        self.routes_dirty = false;
    }
}
