use crate::aggregation::MarketView;
use crate::execution_queues;
use crate::{
    Engine, LedgerAction, LedgerReservation, RejectionOrigin, OMS_MAX_RETAINED_TERMINAL_ORDERS,
};
use hft_core::{
    monotonic_micros, now_micros, HftError, HftResult, OrderId, OrderType, Price, Side, Timestamp,
    VenueId, VenueSymbol,
};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use tracing::warn;

fn reservation_envelope<'a>(
    envelope: &'a ports::OrderIntentEnvelope,
) -> Cow<'a, ports::OrderIntentEnvelope> {
    if envelope.intent.order_type == OrderType::Market && envelope.intent.price.is_some() {
        let mut normalized = envelope.clone();
        normalized.intent.price = None;
        Cow::Owned(normalized)
    } else {
        Cow::Borrowed(envelope)
    }
}

impl Engine {
    /// 提交訂單意圖到執行隊列（用於 dry-run 測試）
    pub fn submit_order_intent(&mut self, intent: ports::OrderIntent) -> Result<(), HftError> {
        self.ensure_accepting_new_intents()?;
        let now = now_micros();
        let mut lifecycle = ports::OrderIntentLifecycle::new(now, Timestamp::MAX);
        lifecycle.timing.intent_emitted_mono_us = Some(monotonic_micros());
        self.apply_intent_execution_limits(&mut lifecycle);
        let account_id = self.account_for_strategy(&intent.strategy_id);
        let mut envelope = ports::OrderIntentEnvelope::new(intent, lifecycle);
        envelope.price_reference = self
            .market_snapshots
            .load()
            .execution_price_reference(&envelope.intent);
        if let Some(account_id) = account_id {
            envelope = envelope.with_account_id(account_id);
        }
        self.validate_intent_queue_gate(&envelope, now, None)
            .map_err(|reason| {
                HftError::Risk(format!("intent execution limit rejected order: {reason:?}"))
            })?;
        let envelope = self
            .review_risk_envelopes(vec![envelope])?
            .pop()
            .ok_or_else(|| HftError::Risk("risk review rejected order intent".into()))?;
        self.enqueue_reserved_intent(envelope, now, None)
    }

    /// 提交帶生命週期的訂單意圖到執行隊列。
    ///
    /// 用於 live/paper/shadow 路徑在進入 execution worker 前拒絕過期或過時意圖。
    pub fn submit_order_intent_envelope(
        &mut self,
        mut envelope: ports::OrderIntentEnvelope,
        now: hft_core::Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), HftError> {
        self.ensure_accepting_intent(envelope.lifecycle.reduce_only)?;
        self.apply_intent_execution_limits(&mut envelope.lifecycle);
        // Supplied reference fields are not runtime authority, including process-local callers.
        envelope.price_reference = self
            .market_snapshots
            .load()
            .execution_price_reference(&envelope.intent);
        let price_protection = self.price_protection_for(&envelope.intent);
        if price_protection == ports::ExecutionPriceProtection::CanonicalBook
            && envelope.source_book_identity.is_none()
            && envelope.lifecycle.source_book_seq.is_some()
        {
            envelope.source_book_identity = envelope
                .intent
                .target_venue
                .map(|venue| VenueSymbol::new(venue, envelope.intent.symbol.clone()));
        }
        self.validate_intent_queue_gate(&envelope, now, latest_book_seq)
            .map_err(|reason| {
                HftError::Execution(format!("intent lifecycle rejected: {reason:?}"))
            })?;
        let envelope = self
            .review_risk_envelopes(vec![envelope])?
            .pop()
            .ok_or_else(|| HftError::Risk("risk review rejected order intent".into()))?;
        self.enqueue_reserved_intent(envelope, now, latest_book_seq)
    }

    pub(crate) fn validate_intent_queue_gate(
        &self,
        envelope: &ports::OrderIntentEnvelope,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> Result<(), ports::OrderIntentRejectReason> {
        match self.price_protection_for(&envelope.intent) {
            ports::ExecutionPriceProtection::CanonicalBook => {
                envelope.validate_canonical_book_pre_execution(now, latest_book_seq)
            }
            ports::ExecutionPriceProtection::VenueQuote => {
                envelope.validate_pre_execution(now, latest_book_seq)
            }
        }
    }

    pub(crate) fn review_risk_envelopes(
        &mut self,
        envelopes: Vec<ports::OrderIntentEnvelope>,
    ) -> HftResult<Vec<ports::OrderIntentEnvelope>> {
        if self.risk_manager.is_none() {
            return Ok(envelopes);
        }
        if let Err(error) = self.account_ledger.validate_risk_readiness() {
            self.account_ledger.require_recovery();
            self.pause_trading();
            return Err(HftError::Risk(error.to_string()));
        }
        let mut prepared = Vec::with_capacity(envelopes.len());
        let mut market_prices: Option<FxHashMap<String, (Option<Price>, Price)>> = None;
        // Market execution keeps its actual arrival reference; risk reviews the admitted
        // worst-case price instead. Never value a market reservation from a later quote.
        for mut envelope in envelopes {
            let reservation =
                match LedgerReservation::from_envelope(&reservation_envelope(&envelope)) {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        warn!(%error, "unpriceable pending order risk rejected");
                        continue;
                    }
                };
            if envelope.intent.order_type == OrderType::Market {
                let bound = reservation.unit_price;
                let tick = envelope
                    .intent
                    .target_venue
                    .and_then(|venue| self.venue_specs.get(&venue))
                    .or_else(|| self.venue_specs.values().next())
                    .map(|spec| spec.tick_size.0)
                    .filter(|tick| *tick > Decimal::ZERO);
                let price = match tick {
                    Some(tick) => bound
                        .0
                        .checked_div(tick)
                        .map(|value| value.ceil())
                        .and_then(|value| value.checked_mul(tick)),
                    None => Some(bound.0),
                };
                let Some(price) = price else {
                    continue;
                };
                let original_price = envelope.intent.price;
                envelope.intent.price = Some(Price(price));
                market_prices
                    .get_or_insert_with(FxHashMap::default)
                    .insert(envelope.client_order_id.clone(), (original_price, bound));
            }
            prepared.push(envelope);
        }
        if prepared.is_empty() {
            return Ok(Vec::new());
        }
        let account = self.account_ledger.account_view();
        let pending_exposure = self.account_ledger.pending_risk_exposures();
        let reviewed = self
            .risk_manager
            .as_mut()
            .expect("risk manager checked")
            .review_envelopes_with_venue_specs(
                prepared,
                ports::RiskReviewContext {
                    account,
                    exposure: account,
                    pending_exposure,
                },
                &self.venue_specs,
            );
        let mut accepted = Vec::with_capacity(reviewed.len());
        for mut envelope in reviewed {
            if !ports::intent_has_required_tokenized_compliance(&envelope.intent) {
                continue;
            }
            if let Some((price, bound)) = market_prices
                .as_ref()
                .and_then(|map| map.get(&envelope.client_order_id).copied())
            {
                if envelope
                    .intent
                    .price
                    .is_none_or(|reviewed_price| reviewed_price.0 < bound.0)
                {
                    continue;
                }
                envelope.intent.price = price;
            }
            LedgerReservation::from_envelope(&reservation_envelope(&envelope))
                .map_err(|error| HftError::Risk(error.to_string()))?;
            accepted.push(envelope);
        }
        Ok(accepted)
    }

    pub(crate) fn enqueue_reserved_intent(
        &mut self,
        envelope: ports::OrderIntentEnvelope,
        now: Timestamp,
        latest_book_seq: Option<u64>,
    ) -> HftResult<()> {
        self.ensure_accepting_intent(envelope.lifecycle.reduce_only)?;
        let price_protection = self.price_protection_for(&envelope.intent);
        if self.execution_queues.is_none() {
            return Err(HftError::Execution(
                "execution queues are not initialized".into(),
            ));
        }
        let client_id = envelope.client_order_id.clone();
        self.account_ledger
            .apply(LedgerAction::SubmitOrder {
                envelope: reservation_envelope(&envelope).into_owned(),
                timestamp_us: now,
            })
            .map_err(|error| HftError::Risk(error.to_string()))?;
        let result = self
            .execution_queues
            .as_mut()
            .expect("checked execution queues")
            .send_lifecycle_intent_with_price_protection(
                envelope,
                now,
                latest_book_seq,
                price_protection,
            );
        if let Err(ref error) = result {
            let _ = self.account_ledger.apply(LedgerAction::RejectOrder {
                order_id: OrderId(client_id),
                origin: RejectionOrigin::UnsubmittedIntent,
                reason: format!("intent rejected before queue admission: {error:?}"),
                final_venue_proof: false,
                timestamp_us: now,
            });
            if self.account_ledger.terminal_order_count() > OMS_MAX_RETAINED_TERMINAL_ORDERS {
                let pruned = self
                    .account_ledger
                    .prune_terminal_orders_returning_ids(OMS_MAX_RETAINED_TERMINAL_ORDERS);
                for oid in pruned {
                    self.order_submit_ts.remove(&oid);
                }
            }
        }
        result.map_err(|error| match error {
            execution_queues::LifecycleIntentSubmitError::LifecycleRejected { reason, .. } => {
                HftError::Risk(format!("intent lifecycle rejected: {reason:?}"))
            }
            execution_queues::LifecycleIntentSubmitError::QueueFull { .. } => {
                HftError::Execution("execution intent queue is full".into())
            }
        })
    }

    pub(crate) fn requires_arrival_quote(intent: &ports::OrderIntent) -> bool {
        matches!(intent.order_type, OrderType::Market)
            || intent.time_in_force == hft_core::TimeInForce::IOC
    }

    pub(crate) fn capture_arrival_price(
        intent: &mut ports::OrderIntent,
        event_book: Option<ports::L2BookView<'_>>,
    ) -> Option<hft_core::Price> {
        event_book.and_then(|book| {
            if book.symbol != &intent.symbol {
                return None;
            }
            let price = match intent.side {
                Side::Buy => book.ask_prices.first().copied().map(hft_core::Price::from),
                Side::Sell => book.bid_prices.first().copied().map(hft_core::Price::from),
            }?;
            match intent.target_venue {
                Some(venue) if venue != book.venue => None,
                Some(_) => Some(price),
                None => {
                    intent.target_venue = Some(book.venue);
                    Some(price)
                }
            }
        })
    }

    pub(crate) fn capture_prediction_arrival_price(
        intent: &ports::OrderIntent,
        market: &MarketView,
        now: Timestamp,
        max_age_us: u64,
    ) -> Option<hft_core::Price> {
        if intent.target_venue != Some(VenueId::POLYMARKET) {
            return None;
        }
        let reference = market.execution_price_reference(intent)?;
        let age = now.checked_sub(reference.received_at.as_micros())?;
        (age <= max_age_us).then_some(reference.price)
    }

    pub(crate) fn capture_market_view_arrival_price(
        intent: &ports::OrderIntent,
        market: &MarketView,
        now: Timestamp,
        max_age_us: u64,
        require_fresh_local_receive: bool,
    ) -> Option<hft_core::Price> {
        if let Some(reference) = market.execution_price_reference(intent) {
            if max_age_us == 0
                || now
                    .checked_sub(reference.received_at.as_micros())
                    .is_some_and(|age| age <= max_age_us)
            {
                return Some(reference.price);
            }
            return None;
        }
        if require_fresh_local_receive {
            return None;
        }
        let venue = intent.target_venue?;
        let key = VenueSymbol::new(venue, intent.symbol.clone());
        match intent.side {
            Side::Buy => market.get_best_ask_for_venue(&key).map(|(p, _)| p),
            Side::Sell => market.get_best_bid_for_venue(&key).map(|(p, _)| p),
        }
    }

    /// 從市場事件中提取時間戳
    pub(crate) fn extract_event_timestamp(&self, event: &ports::MarketEvent) -> Option<u64> {
        event.ordering_timestamp_us()
    }
}
