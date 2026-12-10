//! Sequence-validated Binance orderbook state and live crossed-book validator.

#![forbid(unsafe_code)]

use hft_core::{HftError, HftResult, Price, Quantity, Symbol};
use ports::{BookLevel, BookUpdate, MarketEvent, MarketSnapshot};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Default)]
pub(crate) struct DepthSequenceTracker {
    last_update_ids: HashMap<Symbol, u64>,
    synchronized_usdm_updates: HashSet<Symbol>,
    usdm: bool,
}

impl DepthSequenceTracker {
    pub(crate) fn from_snapshots<'a>(
        snapshots: impl IntoIterator<Item = &'a MarketSnapshot>,
        usdm: bool,
    ) -> Self {
        Self {
            last_update_ids: snapshots
                .into_iter()
                .map(|snapshot| (snapshot.symbol.clone(), snapshot.sequence))
                .collect(),
            synchronized_usdm_updates: HashSet::new(),
            usdm,
        }
    }

    pub(crate) fn reset_from_snapshot(&mut self, snapshot: &MarketSnapshot) {
        self.last_update_ids
            .insert(snapshot.symbol.clone(), snapshot.sequence);
        self.synchronized_usdm_updates.remove(&snapshot.symbol);
    }

    pub(crate) fn clear_symbol(&mut self, symbol: Option<&Symbol>) {
        match symbol {
            Some(sym) => {
                self.last_update_ids.remove(sym);
                self.synchronized_usdm_updates.remove(sym);
            }
            None => {
                self.last_update_ids.clear();
                self.synchronized_usdm_updates.clear();
            }
        }
    }

    /// Returns `true` when the event must be forwarded and `false` for a stale depth event.
    pub(crate) fn validate_and_advance(
        &mut self,
        event: &MarketEvent,
        previous_update_id: Option<u64>,
    ) -> HftResult<bool> {
        let MarketEvent::Update(BookUpdate {
            symbol,
            first_sequence,
            sequence,
            ..
        }) = event
        else {
            return Ok(true);
        };
        let Some(previous) = self.last_update_ids.get(symbol).copied() else {
            return Err(HftError::Network(format!(
                "Binance depth update arrived before snapshot for {}",
                symbol.as_str()
            )));
        };
        let expected = previous.saturating_add(1);
        if *sequence < expected {
            return Ok(false);
        }
        let first = first_sequence.unwrap_or(*sequence);
        if first > expected {
            return Err(HftError::Network(format!(
                "Binance depth sequence gap for {}: expected {}, received {}-{}",
                symbol.as_str(),
                expected,
                first,
                sequence
            )));
        }
        if self.usdm {
            let previous_update_id = previous_update_id.ok_or_else(|| {
                HftError::Network(format!(
                    "Binance USD-M depth update omitted pu for {}",
                    symbol.as_str()
                ))
            })?;
            if self.synchronized_usdm_updates.contains(symbol) && previous_update_id != previous {
                return Err(HftError::Network(format!(
                    "Binance USD-M depth pu gap for {}: expected {}, received {}",
                    symbol.as_str(),
                    previous,
                    previous_update_id
                )));
            }
            self.synchronized_usdm_updates.insert(symbol.clone());
        }
        self.last_update_ids.insert(symbol.clone(), *sequence);
        Ok(true)
    }
}

/// Canonical cumulative Binance book projection.
///
/// The adapter owns snapshot/delta state so collectors and live streams share one
/// book merge and crossed-book check. A disconnect or rejected sequence clears the
/// projection; callers must wait for the next snapshot before persisting it.
#[derive(Debug, Clone, Default)]
pub struct BinanceBook {
    symbol: Option<Symbol>,
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    sequence: u64,
    ready: bool,
}

impl BinanceBook {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn validate_levels(levels: &[BookLevel]) -> HftResult<()> {
        for level in levels {
            if level.price.0 <= Decimal::ZERO || level.quantity.0 < Decimal::ZERO {
                return Err(HftError::Parse(format!(
                    "Binance book level is invalid price={} quantity={}",
                    level.price, level.quantity
                )));
            }
        }
        Ok(())
    }

    fn apply_levels(
        levels: &[BookLevel],
        target: &mut BTreeMap<Decimal, Decimal>,
    ) -> HftResult<()> {
        Self::validate_levels(levels)?;
        for level in levels {
            if level.quantity.0.is_zero() {
                target.remove(&level.price.0);
            } else {
                target.insert(level.price.0, level.quantity.0);
            }
        }
        Ok(())
    }

    pub(crate) fn validate_not_crossed(
        bids: &BTreeMap<Decimal, Decimal>,
        asks: &BTreeMap<Decimal, Decimal>,
    ) -> HftResult<()> {
        if let Some((best_bid, best_ask)) = bids
            .last_key_value()
            .zip(asks.first_key_value())
            .map(|((bid, _), (ask, _))| (*bid, *ask))
        {
            if best_bid >= best_ask {
                return Err(HftError::Parse(format!(
                    "Binance book is crossed bid={best_bid} ask={best_ask}"
                )));
            }
        }
        Ok(())
    }

    fn snapshot(
        &self,
        timestamp: u64,
        sequence: u64,
        source_venue: Option<hft_core::VenueId>,
        timestamps: hft_core::MarketDataTimestamps,
    ) -> MarketSnapshot {
        MarketSnapshot {
            symbol: self.symbol.clone().expect("ready Binance book has symbol"),
            timestamp,
            bids: self
                .bids
                .iter()
                .rev()
                .map(|(price, quantity)| BookLevel {
                    price: Price(*price),
                    quantity: Quantity(*quantity),
                })
                .collect(),
            asks: self
                .asks
                .iter()
                .map(|(price, quantity)| BookLevel {
                    price: Price(*price),
                    quantity: Quantity(*quantity),
                })
                .collect(),
            sequence,
            source_venue,
            timestamps,
            provider_identity: None,
            is_synthetic: false,
        }
    }

    pub(crate) fn validate_and_apply_snapshot(
        &mut self,
        snapshot: &MarketSnapshot,
    ) -> HftResult<()> {
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        Self::apply_levels(&snapshot.bids, &mut bids)?;
        Self::apply_levels(&snapshot.asks, &mut asks)?;
        Self::validate_not_crossed(&bids, &asks)?;
        self.symbol = Some(snapshot.symbol.clone());
        self.bids = bids;
        self.asks = asks;
        self.sequence = snapshot.sequence;
        self.ready = true;
        Ok(())
    }

    pub(crate) fn validate_and_apply_update(&mut self, update: &BookUpdate) -> HftResult<()> {
        if !self.ready {
            return Err(HftError::Network(format!(
                "Binance book delta arrived before snapshot for {}",
                update.symbol
            )));
        }
        if self.symbol.as_ref() != Some(&update.symbol) {
            return Err(HftError::Network(format!(
                "Binance book symbol changed from {} to {}",
                self.symbol.as_ref().expect("ready Binance book has symbol"),
                update.symbol
            )));
        }
        if update.sequence <= self.sequence {
            return Err(HftError::Network(format!(
                "Binance book sequence regressed from {} to {}",
                self.sequence, update.sequence
            )));
        }
        let expected = self.sequence.saturating_add(1);
        if update
            .first_sequence
            .is_some_and(|first_sequence| first_sequence > expected)
        {
            return Err(HftError::Network(format!(
                "Binance book sequence gap for {}: expected {}, received {:?}-{}",
                update.symbol, expected, update.first_sequence, update.sequence
            )));
        }
        // Validate both sides before mutating so a mid-batch invalid ask cannot
        // leave `self.bids` partially updated.
        Self::validate_levels(&update.bids)?;
        Self::validate_levels(&update.asks)?;
        Self::apply_levels(&update.bids, &mut self.bids)?;
        Self::apply_levels(&update.asks, &mut self.asks)?;
        if let Err(error) = Self::validate_not_crossed(&self.bids, &self.asks) {
            self.clear();
            return Err(error);
        }
        self.sequence = update.sequence;
        Ok(())
    }

    /// Apply one canonical snapshot or sequence-checked delta.
    pub fn apply(&mut self, event: &MarketEvent) -> HftResult<Option<MarketSnapshot>> {
        match event {
            MarketEvent::Snapshot(snapshot) => {
                self.validate_and_apply_snapshot(snapshot)?;
                Ok(Some(self.snapshot(
                    snapshot.timestamp,
                    snapshot.sequence,
                    snapshot.source_venue,
                    snapshot.timestamps,
                )))
            }
            MarketEvent::Update(update) => {
                if !self.ready {
                    return Err(HftError::Network(format!(
                        "Binance book delta arrived before snapshot for {}",
                        update.symbol
                    )));
                }
                if self.symbol.as_ref() != Some(&update.symbol) {
                    return Err(HftError::Network(format!(
                        "Binance book symbol changed from {} to {}",
                        self.symbol.as_ref().expect("ready Binance book has symbol"),
                        update.symbol
                    )));
                }
                if update.sequence <= self.sequence {
                    return Err(HftError::Network(format!(
                        "Binance book sequence regressed from {} to {}",
                        self.sequence, update.sequence
                    )));
                }
                let expected = self.sequence.saturating_add(1);
                if update
                    .first_sequence
                    .is_some_and(|first_sequence| first_sequence > expected)
                {
                    return Err(HftError::Network(format!(
                        "Binance book sequence gap for {}: expected {}, received {:?}-{}",
                        update.symbol, expected, update.first_sequence, update.sequence
                    )));
                }
                let mut bids = self.bids.clone();
                let mut asks = self.asks.clone();
                Self::apply_levels(&update.bids, &mut bids)?;
                Self::apply_levels(&update.asks, &mut asks)?;
                Self::validate_not_crossed(&bids, &asks)?;
                self.bids = bids;
                self.asks = asks;
                self.sequence = update.sequence;
                Ok(Some(self.snapshot(
                    update.timestamp,
                    update.sequence,
                    update.source_venue,
                    update.timestamps,
                )))
            }
            MarketEvent::Disconnect { .. } => {
                self.clear();
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

/// Live `BinanceMarketStream` book & sequence guard combining Spot/USD-M sequence
/// continuity with `BinanceBook::validate_not_crossed` on every snapshot and delta.
#[derive(Debug, Default)]
pub(crate) struct LiveDepthBookValidator {
    sequence_tracker: Option<DepthSequenceTracker>,
    books: HashMap<Symbol, BinanceBook>,
}

impl LiveDepthBookValidator {
    pub(crate) fn new_snapshot_only() -> Self {
        Self::default()
    }

    pub(crate) fn from_snapshots<'a>(
        snapshots: impl IntoIterator<Item = &'a MarketSnapshot>,
        usdm: bool,
    ) -> HftResult<Self> {
        let snapshots: Vec<&MarketSnapshot> = snapshots.into_iter().collect();
        let mut books = HashMap::with_capacity(snapshots.len());
        for snapshot in &snapshots {
            let mut book = BinanceBook::default();
            book.validate_and_apply_snapshot(snapshot)?;
            books.insert(snapshot.symbol.clone(), book);
        }
        let sequence_tracker = DepthSequenceTracker::from_snapshots(snapshots, usdm);
        Ok(Self {
            sequence_tracker: Some(sequence_tracker),
            books,
        })
    }

    /// Validates sequence continuity and uncrossed book state.
    ///
    /// Returns `Ok(true)` to forward, `Ok(false)` to drop a stale pre-snapshot delta,
    /// or `Err(...)` to invalidate the live generation, emit `MarketEvent::Disconnect`,
    /// and trigger reconnect/resubscribe.
    pub(crate) fn validate_and_advance(
        &mut self,
        event: &MarketEvent,
        previous_update_id: Option<u64>,
    ) -> HftResult<bool> {
        match event {
            MarketEvent::Snapshot(snapshot) => {
                self.books
                    .entry(snapshot.symbol.clone())
                    .or_default()
                    .validate_and_apply_snapshot(snapshot)?;
                if let Some(tracker) = &mut self.sequence_tracker {
                    tracker.reset_from_snapshot(snapshot);
                }
                Ok(true)
            }
            MarketEvent::Update(update) => {
                if let Some(tracker) = &mut self.sequence_tracker {
                    if !tracker.validate_and_advance(event, previous_update_id)? {
                        return Ok(false);
                    }
                }
                let Some(book) = self.books.get_mut(&update.symbol) else {
                    return Err(HftError::Network(format!(
                        "Binance depth update arrived before snapshot for {}",
                        update.symbol.as_str()
                    )));
                };
                book.validate_and_apply_update(update)?;
                Ok(true)
            }
            MarketEvent::Disconnect { symbol, .. } => {
                if let Some(tracker) = &mut self.sequence_tracker {
                    tracker.clear_symbol(symbol.as_ref());
                }
                match symbol {
                    Some(sym) => {
                        self.books.remove(sym);
                    }
                    None => self.books.clear(),
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }
}
