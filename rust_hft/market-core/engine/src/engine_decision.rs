//! Common strategy decisions. The adapters own receive times, queue delivery,
//! synchronous replay reservations and latency accounting.
use crate::{Engine, MarketView, TopNSnapshot, TradingMode};
use hft_core::{
    monotonic_micros, AssetClass, HftResult, LocalReceiveTimestamp, OrderType, ProductType,
    TimeInForce, Timestamp, VenueId, VenueSymbol,
};
use ports::{
    L2BookView, MarketEvent, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle, VenueScope,
};
use rustc_hash::FxHashSet;
use std::sync::Arc;
use tracing::warn;

#[derive(Clone, Copy)]
pub(super) enum DecisionClock {
    Live,
    Replay(Timestamp),
}

#[derive(Clone, Copy)]
pub(super) enum Trigger<'a> {
    Market(&'a MarketEvent),
    Clock(Timestamp),
}

impl Trigger<'_> {
    pub(super) fn venue(self) -> Option<VenueId> {
        match self {
            Self::Market(event) => match event {
                MarketEvent::Snapshot(s) => s.source_venue,
                MarketEvent::Update(u) => u.source_venue,
                MarketEvent::Quote(q) => q.source_venue,
                MarketEvent::Trade(t) => t.source_venue,
                MarketEvent::Bar(b) => b.source_venue,
                MarketEvent::Disconnect { source_venue, .. } => *source_venue,
                MarketEvent::Liquidation(_) | MarketEvent::Arbitrage(_) => None,
            },
            Self::Clock(_) => None,
        }
    }
}

impl Engine {
    pub(super) fn stamp_source(
        &self,
        trigger: Trigger<'_>,
        envelope: &mut OrderIntentEnvelope,
        book: Option<L2BookView<'_>>,
    ) {
        envelope.lifecycle.source_feature_ts = match trigger {
            Trigger::Market(event) => self.extract_event_timestamp(event),
            Trigger::Clock(ts) => Some(ts),
        };
        envelope.lifecycle.source_book_seq = book.map(|b| b.sequence).or(match trigger {
            Trigger::Market(MarketEvent::Snapshot(s)) => Some(s.sequence),
            Trigger::Market(MarketEvent::Update(u)) => Some(u.sequence),
            Trigger::Market(MarketEvent::Quote(q)) => Some(q.sequence),
            _ => None,
        });
        envelope.source_book_identity = book
            .map(|b| VenueSymbol::new(b.venue, b.symbol.clone()))
            .or_else(|| match trigger {
                Trigger::Market(event) if envelope.lifecycle.source_book_seq.is_some() => {
                    Engine::event_venue_symbol(event)
                }
                _ => None,
            });
    }
}

pub(super) fn book_view((venue, book): &(VenueId, Arc<TopNSnapshot>)) -> L2BookView<'_> {
    L2BookView {
        symbol: &book.symbol,
        venue: *venue,
        timestamp: book.timestamp,
        sequence: book.sequence,
        bid_prices: &book.bid_prices,
        bid_quantities: &book.bid_quantities,
        ask_prices: &book.ask_prices,
        ask_quantities: &book.ask_quantities,
        is_synthetic: book.is_synthetic,
    }
}

fn prediction_market(intent: &OrderIntent) -> bool {
    intent.asset_class == AssetClass::PredictionMarket
        && intent.product_type == ProductType::PredictionMarket
}

pub(super) struct Reviewed {
    pub intents: Vec<OrderIntentEnvelope>,
    pub before_risk: usize,
    pub risk_ran: bool,
}

impl Engine {
    pub(super) fn collect_proposals(
        &mut self,
        trigger: Trigger<'_>,
        clock: DecisionClock,
        book: Option<L2BookView<'_>>,
        canonical: Option<L2BookView<'_>>,
    ) {
        self.intents_work_buf.clear();
        self.delivery_feedback_buf.clear();
        let event_venue = trigger.venue();
        let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
        let account = ledger.account();
        for (idx, strategy) in self.strategies.iter_mut().enumerate() {
            if self.disabled_strategy_indices.contains(&idx) {
                continue;
            }
            let sid = &self.strategy_instance_ids[idx];
            if let (Some(expected), Some(actual)) = (self.strategy_venue_by_idx[idx], event_venue) {
                if expected != actual && matches!(strategy.venue_scope(), VenueScope::Single) {
                    continue;
                }
            }
            let interval = strategy.clock_interval_micros().filter(|n| *n > 0);
            let intents = match trigger {
                Trigger::Market(event) => strategy.on_market_event_with_context(
                    event,
                    &ports::StrategyContext {
                        account,
                        book: if interval.is_some() { canonical } else { book },
                        ledger: Some(ledger),
                    },
                ),
                Trigger::Clock(ts) if interval.is_some_and(|n| ts.is_multiple_of(n)) => {
                    strategy.on_clock_with_ledger(ts, ledger)
                }
                Trigger::Clock(_) => Vec::new(),
            };
            if !intents.is_empty() {
                let emitted_at = matches!(clock, DecisionClock::Live).then(monotonic_micros);
                let wants_feedback = strategy.wants_delivery_feedback();
                for mut intent in intents {
                    if intent.strategy_id.is_empty() {
                        intent.strategy_id.clone_from(sid);
                    }
                    let mut lifecycle = OrderIntentLifecycle {
                        valid_until: strategy
                            .intent_semantic_deadline(&intent)
                            .unwrap_or(Timestamp::MAX),
                        reduce_only: strategy.intent_is_reduce_only(&intent),
                        ..Default::default()
                    };
                    lifecycle.timing.intent_emitted_mono_us = emitted_at;
                    let account_id = if &intent.strategy_id == sid {
                        self.strategy_account_by_idx[idx].clone()
                    } else {
                        self.strategy_account_mapping
                            .get(&intent.strategy_id)
                            .or_else(|| {
                                let (base, _) = intent.strategy_id.split_once(':')?;
                                self.strategy_account_mapping.get(base)
                            })
                            .cloned()
                    };
                    let custom_id = strategy.intent_client_order_id(&intent);
                    // Replay must never advance the live process-wide ID counter.
                    let client_id = match (custom_id, clock) {
                        (Some(id), _) => Some(id),
                        (None, DecisionClock::Live) => None,
                        (None, DecisionClock::Replay(ts)) => {
                            self.replay_intent_seq = self.replay_intent_seq.saturating_add(1);
                            Some(format!("r{:x}_{:x}", ts, self.replay_intent_seq))
                        }
                    };
                    let mut envelope = match client_id {
                        Some(client_order_id) => OrderIntentEnvelope {
                            intent,
                            lifecycle,
                            client_order_id,
                            account_id: None,
                            price_reference: None,
                            source_book_identity: None,
                        },
                        None => OrderIntentEnvelope::new(intent, lifecycle),
                    };
                    envelope.account_id = account_id;
                    if wants_feedback || prediction_market(&envelope.intent) {
                        self.delivery_feedback_buf.push((
                            idx,
                            envelope.intent.clone(),
                            envelope.client_order_id.clone(),
                        ));
                    }
                    self.intents_work_buf.push(envelope);
                }
            }
            let cancels = strategy.drain_cancel_requests();
            if !cancels.is_empty() {
                self.strategy_cancels_buf.push((idx, cancels));
            }
        }
        if !self.strategy_cancels_buf.is_empty() {
            let mut cancels = std::mem::take(&mut self.strategy_cancels_buf);
            for (idx, requests) in cancels.drain(..) {
                self.dispatch_strategy_cancel_requests(idx, requests);
            }
            self.strategy_cancels_buf = cancels;
        }
    }

    fn price_proposal(
        &self,
        envelope: &mut OrderIntentEnvelope,
        book: Option<L2BookView<'_>>,
        market: &MarketView,
        clock: DecisionClock,
        now: Timestamp,
    ) -> bool {
        let intent = &mut envelope.intent;
        let lifecycle = &mut envelope.lifecycle;
        if lifecycle.max_slippage_bps.is_some() {
            if intent.target_venue.is_none() {
                Self::capture_arrival_price(intent, book);
            }
            envelope.price_reference = market.execution_price_reference(intent);
            if let (DecisionClock::Replay(ts), Some(reference)) =
                (clock, &mut envelope.price_reference)
            {
                if reference.received_at.as_micros() > ts {
                    reference.received_at = LocalReceiveTimestamp::new(ts);
                }
            }
        }
        if !Self::requires_arrival_quote(intent) {
            return true;
        }
        let arrival = if prediction_market(intent)
            && intent.time_in_force == TimeInForce::IOC
            && book.is_some_and(|book| book.symbol != &intent.symbol)
        {
            Self::capture_prediction_arrival_price(
                intent,
                market,
                now,
                self.config.intent_max_latency_us,
            )
        } else {
            Self::capture_arrival_price(intent, book).or_else(|| {
                if intent.order_type != OrderType::Limit
                    || intent.time_in_force != TimeInForce::IOC
                    || intent.target_venue.is_none()
                {
                    return None;
                }
                Self::capture_market_view_arrival_price(
                    intent,
                    market,
                    now,
                    self.config.intent_max_latency_us,
                    lifecycle.max_slippage_bps.is_some(),
                )
            })
        };
        lifecycle.arrival_price = arrival;
        if intent.order_type == OrderType::Market {
            intent.price = arrival;
        }
        arrival.is_some()
    }

    pub(super) fn review_proposals(
        &mut self,
        clock: DecisionClock,
        received_at: Timestamp,
        now: Timestamp,
        book: Option<L2BookView<'_>>,
    ) -> HftResult<Reviewed> {
        let mut proposals = std::mem::take(&mut self.intents_work_buf);
        let market = self.market_snapshots.load();
        let mut unpriced = 0;
        proposals.retain_mut(|envelope| {
            if self.feed_validity.should_suppress_intent(&envelope.intent) {
                return false;
            }
            envelope.lifecycle.created_ts = received_at;
            self.apply_intent_execution_limits(&mut envelope.lifecycle);
            // A deadline cannot be repaired by a better price. Avoid crossing
            // the market lookup boundary for already expired proposals.
            if envelope.lifecycle.is_expired_at(now) {
                if matches!(clock, DecisionClock::Live) {
                    warn!(
                        now,
                        valid_until = envelope.lifecycle.valid_until,
                        "execution envelope expired before pricing"
                    );
                }
                return false;
            }
            if !self.price_proposal(envelope, book, &market, clock, now) {
                unpriced += 1;
                return false;
            }
            let validation = envelope.validate_pre_risk(now, None).and_then(|()| {
                if self.price_protection_for(&envelope.intent)
                    == ports::ExecutionPriceProtection::CanonicalBook
                {
                    envelope.validate_slippage_reference(now, envelope.price_reference.as_ref())
                } else {
                    Ok(())
                }
            });
            if let Err(reason) = validation {
                if matches!(clock, DecisionClock::Live) {
                    warn!(?reason, "execution envelope rejected before risk review");
                }
                return false;
            }
            true
        });
        if unpriced > 0 && matches!(clock, DecisionClock::Live) {
            warn!(
                rejected = unpriced,
                "market or IOC intents rejected because no current executable quote was available"
            );
        }
        let before_risk = proposals.len();
        let risk_ran = before_risk > 0 && self.risk_manager.is_some();
        if risk_ran {
            proposals = match self.review_risk_envelopes(proposals) {
                Ok(approved) => approved,
                Err(error) => {
                    self.notify_delivery(&FxHashSet::default());
                    return Err(error);
                }
            };
        }
        Ok(Reviewed {
            intents: proposals,
            before_risk,
            risk_ran,
        })
    }

    pub(super) fn enforce_trading_mode(&self, approved: &mut Vec<OrderIntentEnvelope>) {
        let before = approved.len();
        match self.stats.trading_mode {
            TradingMode::Paused => {
                let account = self.account_ledger.account_view();
                approved.retain(|envelope| {
                    envelope.lifecycle.reduce_only
                        && Self::is_valid_reduce_only_close(&envelope.intent, account)
                });
            }
            TradingMode::Emergency => approved.clear(),
            TradingMode::Normal | TradingMode::Degraded => {}
        }
        if approved.len() < before {
            warn!(mode=?self.stats.trading_mode, blocked=before-approved.len(), "trading mode blocked strategy proposals");
        }
    }

    pub(super) fn notify_delivery(&mut self, admitted: &FxHashSet<String>) {
        for (idx, intent, client_order_id) in self.delivery_feedback_buf.drain(..) {
            let outcome = if admitted.contains(&client_order_id) {
                ports::IntentSubmissionResult::Enqueued {
                    client_order_id: &client_order_id,
                }
            } else {
                ports::IntentSubmissionResult::NotSubmitted
            };
            self.strategies[idx].observe_intent_submission_with_ledger(
                &intent,
                outcome,
                &self.account_ledger,
            );
        }
    }
}
