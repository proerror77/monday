//! Deterministic Phase C strategy dispatch, risk review, and synchronous
//! `AccountLedger` intent reservation for [`Engine`].

#![forbid(unsafe_code)]

use crate::{Engine, LedgerAction, TradingMode};
use hft_core::{HftResult, LocalReceiveTimestamp, OrderId, OrderType, Timestamp, VenueSymbol};
use ports::{MarketEvent, OrderIntentEnvelope, OrderIntentLifecycle, VenueScope};
use std::collections::HashSet;

impl Engine {
    pub(crate) fn dispatch_frame_events_deterministic(
        &mut self,
        packet_ts_us: Timestamp,
        frame_events: &[MarketEvent],
        submitted_out: &mut Vec<OrderIntentEnvelope>,
    ) -> HftResult<()> {
        let current_market = self.market_snapshots.load();
        for event in frame_events {
            if self.feed_validity.should_suppress_dispatch(event) {
                continue;
            }
            let key = Self::event_venue_symbol(event);
            if let Some(ref k) = key {
                let _ = self.feed_validity.take_requote_due(k);
            }
            let post_book = key.as_ref().and_then(|k| {
                self.aggregation_engine
                    .orderbooks
                    .get(k)
                    .cloned()
                    .map(|snap| (k.venue, snap))
            });
            let canonical_post_book =
                if matches!(event, MarketEvent::Snapshot(_) | MarketEvent::Update(_)) {
                    key.as_ref().and_then(|k| {
                        self.aggregation_engine
                            .canonical_top_n(k)
                            .map(|snap| (k.venue, snap))
                    })
                } else {
                    None
                };
            let l2_book = post_book.as_ref().map(|(venue, book)| ports::L2BookView {
                symbol: &book.symbol,
                venue: *venue,
                timestamp: book.timestamp,
                sequence: book.sequence,
                bid_prices: &book.bid_prices,
                bid_quantities: &book.bid_quantities,
                ask_prices: &book.ask_prices,
                ask_quantities: &book.ask_quantities,
                is_synthetic: book.is_synthetic,
            });
            let canonical_l2 =
                canonical_post_book
                    .as_ref()
                    .map(|(venue, book)| ports::L2BookView {
                        symbol: &book.symbol,
                        venue: *venue,
                        timestamp: book.timestamp,
                        sequence: book.sequence,
                        bid_prices: &book.bid_prices,
                        bid_quantities: &book.bid_quantities,
                        ask_prices: &book.ask_prices,
                        ask_quantities: &book.ask_quantities,
                        is_synthetic: book.is_synthetic,
                    });

            let mut intents_buf = Vec::new();
            let mut delivery_feedback = Vec::new();
            let mut strategy_cancels: Vec<(usize, Vec<OrderId>)> = Vec::new();

            let event_venue = match event {
                MarketEvent::Snapshot(s) => s.source_venue,
                MarketEvent::Update(u) => u.source_venue,
                MarketEvent::Quote(q) => q.source_venue,
                MarketEvent::Trade(t) => t.source_venue,
                MarketEvent::Bar(b) => b.source_venue,
                MarketEvent::Disconnect { source_venue, .. } => *source_venue,
                MarketEvent::Arbitrage(_) => None,
            };

            let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
            let account_view = ledger.account();
            let strategy_account_mapping = &self.strategy_account_mapping;

            for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
                if self.disabled_strategy_indices.contains(&strategy_idx) {
                    continue;
                }
                let sid = self
                    .strategy_instance_ids
                    .get(strategy_idx)
                    .map(String::as_str)
                    .unwrap_or("unknown");
                if matches!(strategy.venue_scope(), VenueScope::Single) {
                    if let (Some(&expected), Some(actual)) =
                        (self.strategy_venue_mapping.get(sid), event_venue)
                    {
                        if expected != actual {
                            continue;
                        }
                    }
                }
                let ctx = ports::StrategyContext {
                    account: account_view,
                    book: if strategy
                        .clock_interval_micros()
                        .is_some_and(|interval| interval > 0)
                    {
                        canonical_l2
                    } else {
                        l2_book
                    },
                    ledger: Some(ledger),
                };
                let mut intents = strategy.on_market_event_with_context(event, &ctx);
                let wants_feedback = strategy.wants_delivery_feedback();
                for intent in &mut intents {
                    if intent.strategy_id.is_empty() {
                        intent.strategy_id = sid.to_string();
                    }
                }
                for intent in intents {
                    let mut lifecycle = OrderIntentLifecycle {
                        created_ts: packet_ts_us,
                        ..Default::default()
                    };
                    if let Some(deadline) = strategy.intent_semantic_deadline(&intent) {
                        lifecycle.valid_until = lifecycle.valid_until.min(deadline);
                    }
                    lifecycle.reduce_only = strategy.intent_is_reduce_only(&intent);
                    let account_id = strategy_account_mapping
                        .get(&intent.strategy_id)
                        .cloned()
                        .or_else(|| {
                            intent
                                .strategy_id
                                .split_once(':')
                                .and_then(|(base, _)| strategy_account_mapping.get(base).cloned())
                        });
                    let client_order_id =
                        strategy.intent_client_order_id(&intent).unwrap_or_else(|| {
                            self.replay_intent_seq = self.replay_intent_seq.saturating_add(1);
                            format!("r{:x}_{:x}", packet_ts_us, self.replay_intent_seq)
                        });
                    let envelope = OrderIntentEnvelope {
                        intent,
                        lifecycle,
                        client_order_id,
                        account_id,
                        price_reference: None,
                        source_book_identity: None,
                    };
                    if wants_feedback {
                        delivery_feedback.push((
                            strategy_idx,
                            envelope.intent.clone(),
                            envelope.client_order_id.clone(),
                        ));
                    }
                    intents_buf.push(envelope);
                }
                let cancels = strategy.drain_cancel_requests();
                if !cancels.is_empty() {
                    strategy_cancels.push((strategy_idx, cancels));
                }
            }
            for (strategy_idx, cancels) in strategy_cancels {
                self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
            }

            if intents_buf.is_empty() {
                continue;
            }
            intents_buf
                .retain(|envelope| !self.feed_validity.should_suppress_intent(&envelope.intent));
            for envelope in &mut intents_buf {
                self.apply_intent_execution_limits(&mut envelope.lifecycle);
                if envelope.lifecycle.max_slippage_bps.is_some() {
                    if envelope.intent.target_venue.is_none() {
                        Self::capture_arrival_price(&mut envelope.intent, l2_book);
                    }
                    envelope.price_reference = current_market
                        .execution_price_reference(&envelope.intent)
                        .map(|mut reference| {
                            if reference.received_at.as_micros() > packet_ts_us {
                                reference.received_at = LocalReceiveTimestamp::new(packet_ts_us);
                            }
                            reference
                        });
                }
            }
            if intents_buf
                .iter()
                .any(|envelope| Self::requires_arrival_quote(&envelope.intent))
            {
                intents_buf.retain_mut(|envelope| {
                    if !Self::requires_arrival_quote(&envelope.intent) {
                        return true;
                    }
                    let arrival_price = Self::capture_arrival_price(&mut envelope.intent, l2_book)
                        .or_else(|| {
                            (envelope.intent.order_type == OrderType::Limit
                                && envelope.intent.time_in_force == hft_core::TimeInForce::IOC
                                && envelope.intent.target_venue.is_some())
                            .then(|| {
                                Self::capture_market_view_arrival_price(
                                    &envelope.intent,
                                    &current_market,
                                    packet_ts_us,
                                    self.config.intent_max_latency_us,
                                    envelope.lifecycle.max_slippage_bps.is_some(),
                                )
                            })
                            .flatten()
                        });
                    envelope.lifecycle.arrival_price = arrival_price;
                    if matches!(envelope.intent.order_type, OrderType::Market) {
                        envelope.intent.price = arrival_price;
                    }
                    arrival_price.is_some()
                });
            }
            intents_buf.retain(|envelope| {
                envelope
                    .validate_pre_risk(packet_ts_us, None)
                    .and_then(|()| {
                        if self.price_protection_for(&envelope.intent)
                            == ports::ExecutionPriceProtection::CanonicalBook
                        {
                            envelope.validate_slippage_reference(
                                packet_ts_us,
                                envelope.price_reference.as_ref(),
                            )
                        } else {
                            Ok(())
                        }
                    })
                    .is_ok()
            });
            let mut intents_to_send = if !intents_buf.is_empty() && self.risk_manager.is_some() {
                self.review_risk_envelopes(intents_buf)?
            } else {
                intents_buf
            };
            match self.stats.trading_mode {
                TradingMode::Paused => {
                    let account = self.account_ledger.account_view();
                    intents_to_send.retain(|envelope| {
                        envelope.lifecycle.reduce_only
                            && Self::is_valid_reduce_only_close(&envelope.intent, account)
                    });
                }
                TradingMode::Emergency => intents_to_send.clear(),
                TradingMode::Normal | TradingMode::Degraded => {}
            }

            let latest_book_seq = l2_book.and_then(|book| {
                self.aggregation_engine
                    .orderbooks
                    .get(&VenueSymbol::new(book.venue, book.symbol.clone()))
                    .map(|snap| snap.sequence)
            });
            let mut admitted_ids = HashSet::new();
            for mut envelope in intents_to_send {
                self.apply_intent_execution_limits(&mut envelope.lifecycle);
                envelope.lifecycle.source_feature_ts = self.extract_event_timestamp(event);
                envelope.lifecycle.source_book_seq =
                    l2_book.map(|book| book.sequence).or(match event {
                        MarketEvent::Snapshot(s) => Some(s.sequence),
                        MarketEvent::Update(u) => Some(u.sequence),
                        MarketEvent::Quote(q) => Some(q.sequence),
                        _ => None,
                    });
                envelope.source_book_identity = l2_book
                    .map(|book| VenueSymbol::new(book.venue, book.symbol.clone()))
                    .or_else(|| key.clone());
                if self
                    .ensure_accepting_intent(envelope.lifecycle.reduce_only)
                    .is_err()
                    || self
                        .validate_intent_queue_gate(&envelope, packet_ts_us, latest_book_seq)
                        .is_err()
                {
                    continue;
                }
                let mut ledger_env = envelope.clone();
                if ledger_env.intent.order_type == OrderType::Market {
                    ledger_env.intent.price = None;
                }
                if self
                    .account_ledger
                    .apply(LedgerAction::SubmitOrder {
                        envelope: ledger_env,
                        timestamp_us: packet_ts_us,
                    })
                    .is_ok()
                {
                    admitted_ids.insert(envelope.client_order_id.clone());
                    submitted_out.push(envelope);
                }
            }
            let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
            for (strategy_index, intent, client_order_id) in delivery_feedback {
                let outcome = if admitted_ids.contains(&client_order_id) {
                    ports::IntentSubmissionResult::Enqueued {
                        client_order_id: &client_order_id,
                    }
                } else {
                    ports::IntentSubmissionResult::NotSubmitted
                };
                self.strategies[strategy_index]
                    .observe_intent_submission_with_ledger(&intent, outcome, ledger);
            }
        }
        Ok(())
    }
}
