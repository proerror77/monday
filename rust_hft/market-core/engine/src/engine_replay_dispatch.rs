//! Deterministic Phase C strategy dispatch, risk review, and synchronous
//! `AccountLedger` intent reservation for [`Engine`].

#![forbid(unsafe_code)]

use crate::engine_decision::{book_view, DecisionClock, Trigger};
use crate::Engine;
use hft_core::{HftResult, Timestamp};
use ports::{MarketEvent, OrderIntentEnvelope};
use rustc_hash::FxHashSet;

impl Engine {
    pub(crate) fn dispatch_frame_events_deterministic(
        &mut self,
        packet_ts_us: Timestamp,
        frame_events: &[MarketEvent],
        submitted_out: &mut Vec<OrderIntentEnvelope>,
    ) -> HftResult<()> {
        let clock = DecisionClock::Replay(packet_ts_us);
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
            let canonical_post_book = if self.strategy_clock_quantum_us.is_some()
                && matches!(event, MarketEvent::Snapshot(_) | MarketEvent::Update(_))
            {
                key.as_ref().and_then(|k| {
                    self.aggregation_engine
                        .canonical_top_n(k)
                        .map(|snap| (k.venue, snap))
                })
            } else {
                None
            };
            let trigger = Trigger::Market(event);
            let l2_book = post_book.as_ref().map(book_view);
            self.collect_proposals(
                trigger,
                clock,
                l2_book,
                canonical_post_book.as_ref().map(book_view),
            );
            if self.intents_work_buf.is_empty() {
                continue;
            }
            let mut approved = self
                .review_proposals(clock, packet_ts_us, packet_ts_us, l2_book)?
                .intents;
            self.enforce_trading_mode(&mut approved);
            // Replay reads the post-frame book directly. No ingress can advance
            // its sequence between strategy invocation and reservation.
            let latest_book_seq = l2_book.map(|book| book.sequence);
            let track_admitted = !self.delivery_feedback_buf.is_empty();
            let mut admitted_ids = FxHashSet::default();
            for mut envelope in approved.drain(..) {
                self.apply_intent_execution_limits(&mut envelope.lifecycle);
                self.stamp_source(trigger, &mut envelope, l2_book);
                if self
                    .ensure_accepting_intent(envelope.lifecycle.reduce_only)
                    .is_err()
                    || self
                        .validate_intent_queue_gate(&envelope, packet_ts_us, latest_book_seq)
                        .is_err()
                {
                    continue;
                }
                if self
                    .account_ledger
                    .submit_order_ref(&envelope, true, packet_ts_us)
                    .is_ok()
                {
                    if track_admitted {
                        admitted_ids.insert(envelope.client_order_id.clone());
                    }
                    submitted_out.push(envelope);
                }
            }
            self.notify_delivery(&admitted_ids);
            self.intents_work_buf = approved;
        }
        Ok(())
    }
}
