//! Deterministic probability reversal. Execution and account truth remain shared.
#![forbid(unsafe_code)]
pub mod logic;
use hft_core::{
    AssetClass, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
};
use hft_model_runtime::prediction_probability::{BinaryEpisodeV1, ProbabilityReversalSpecV1};
use logic::{Outcome, Thresholds};
use ports::{
    AccountView, ExecutionEvent, LedgerReadView, MarketEvent, OrderIntent, Strategy,
    StrategyContext,
};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProbabilityStrategyError {
    #[error("invalid fixed probability specification: {0}")]
    Spec(#[from] hft_model_runtime::prediction_probability::ProbabilitySpecError),
    #[error("strategy name and positive per-order limits are required")]
    Limits,
}
#[derive(Debug, Clone)]
pub struct ProbabilityStrategyConfig {
    pub name: String,
    pub spec: ProbabilityReversalSpecV1,
    pub max_order_notional: Decimal,
    pub max_order_quantity: Decimal,
}
#[derive(Debug, Clone, Copy)]
struct Quote {
    ask: Decimal,
    observed: Timestamp,
    sequence: u64,
}
#[derive(Debug, Clone, Copy)]
struct QuoteObservation<'a> {
    token: &'a Symbol,
    bid: Decimal,
    ask: Decimal,
    observed: Timestamp,
    sequence: u64,
}
pub struct ProbabilityReversalStrategy {
    config: ProbabilityStrategyConfig,
    thresholds: Thresholds,
    tokens: HashMap<Symbol, (usize, Outcome)>,
    quotes: HashMap<Symbol, Quote>,
    bound_books: HashSet<Symbol>,
    previous: HashMap<usize, f64>,
    retired: HashSet<usize>,
    counted_entry_orders: HashSet<OrderId>,
    day: Option<u64>,
    daily_entries: u32,
}
impl ProbabilityReversalStrategy {
    pub fn new(config: ProbabilityStrategyConfig) -> Result<Self, ProbabilityStrategyError> {
        config.spec.validate()?;
        if config.name.trim().is_empty()
            || config.max_order_notional <= Decimal::ZERO
            || config.max_order_quantity <= Decimal::ZERO
        {
            return Err(ProbabilityStrategyError::Limits);
        }
        let mut tokens = HashMap::new();
        for (index, episode) in config.spec.episodes.iter().enumerate() {
            tokens.insert(Symbol::new(&episode.up_token), (index, Outcome::Up));
            tokens.insert(Symbol::new(&episode.down_token), (index, Outcome::Down));
        }
        let p = &config.spec;
        let thresholds = Thresholds {
            prev_prob_low: p.prev_prob_low,
            curr_prob_high: p.curr_prob_high,
            prev_prob_high: p.prev_prob_high,
            curr_prob_low: p.curr_prob_low,
            take_profit_prob: p.take_profit_prob,
            stop_loss_prob: p.stop_loss_prob,
        };
        Ok(Self {
            config,
            thresholds,
            tokens,
            quotes: HashMap::new(),
            bound_books: HashSet::new(),
            previous: HashMap::new(),
            retired: HashSet::new(),
            counted_entry_orders: HashSet::new(),
            day: None,
            daily_entries: 0,
        })
    }
    fn position_qty(
        token: &Symbol,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Decimal {
        match ledger {
            Some(view) => view.position_qty(token),
            None => account
                .positions
                .get(token)
                .map_or(Decimal::ZERO, |p| p.quantity.0),
        }
    }
    fn has_open_order(token: &Symbol, ledger: Option<&dyn LedgerReadView>) -> bool {
        ledger.is_some_and(|view| view.has_open_order_for_symbol(token))
    }
    fn intent(
        &self,
        index: usize,
        token: Symbol,
        side: Side,
        price: Decimal,
        quantity: Decimal,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if quantity <= Decimal::ZERO || Self::has_open_order(&token, ledger) {
            return Vec::new();
        }
        let cap_by_price = self
            .config
            .max_order_notional
            .checked_div(price)
            .unwrap_or(self.config.max_order_quantity);
        let quantity = quantity
            .min(cap_by_price)
            .min(self.config.max_order_quantity)
            .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
        if quantity <= Decimal::ZERO {
            return Vec::new();
        }
        debug_assert!(index < self.config.spec.episodes.len());
        vec![OrderIntent::prediction_market(
            ports::OrderIntentSpec {
                symbol: token,
                side,
                quantity: Quantity(quantity),
                order_type: OrderType::Limit,
                price: Some(Price(price)),
                time_in_force: TimeInForce::IOC,
                strategy_id: self.config.name.clone(),
            },
            VenueId::POLYMARKET,
        )]
    }
    fn quote(
        &mut self,
        obs: QuoteObservation<'_>,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        let Some(&(index, outcome)) = self.tokens.get(obs.token) else {
            return Vec::new();
        };
        if self.retired.contains(&index)
            || self
                .quotes
                .get(obs.token)
                .is_some_and(|q| obs.observed <= q.observed || obs.sequence <= q.sequence)
        {
            return Vec::new();
        }
        let episode = &self.config.spec.episodes[index];
        if obs.observed < episode.start_us
            || obs.observed >= episode.end_us
            || obs.bid <= Decimal::ZERO
            || obs.bid >= Decimal::ONE
            || obs.ask <= Decimal::ZERO
            || obs.ask >= Decimal::ONE
            || obs.bid > obs.ask
        {
            self.quotes.remove(obs.token);
            self.previous.remove(&index);
            return Vec::new();
        }
        self.quotes.insert(
            obs.token.clone(),
            Quote {
                ask: obs.ask,
                observed: obs.observed,
                sequence: obs.sequence,
            },
        );
        let day = obs.observed / 86_400_000_000;
        if self.day != Some(day) {
            self.day = Some(day);
            self.daily_entries = 0;
            self.counted_entry_orders.clear();
        }
        let probability = obs.ask.to_f64().unwrap_or(f64::NAN);
        let held = Self::position_qty(obs.token, account, ledger);
        if held > Decimal::ZERO && self.thresholds.exit(probability) {
            if outcome == Outcome::Up {
                self.previous.insert(index, probability);
            }
            return self.intent(index, obs.token.clone(), Side::Sell, obs.bid, held, ledger);
        }
        if outcome == Outcome::Down {
            return Vec::new();
        }
        let previous = self.previous.insert(index, probability);
        let remaining = (episode.end_us - obs.observed) / 1_000_000;
        let canonical_account = ledger.map_or(account, LedgerReadView::account);
        if remaining < self.config.spec.min_time_remaining_secs
            || remaining > self.config.spec.max_time_remaining_secs
            || self.daily_entries >= self.config.spec.max_daily_trades
            || canonical_account
                .positions
                .iter()
                .filter(|(symbol, p)| {
                    self.tokens.contains_key(*symbol) && p.quantity.0 > Decimal::ZERO
                })
                .count()
                >= self.config.spec.max_positions
        {
            return Vec::new();
        }
        let Some(direction) = previous.and_then(|p| self.thresholds.entry(p, probability)) else {
            return Vec::new();
        };
        let selected = Symbol::new(match direction {
            Outcome::Up => &episode.up_token,
            Outcome::Down => &episode.down_token,
        });
        if Self::position_qty(&selected, account, ledger) > Decimal::ZERO
            || Self::has_open_order(&selected, ledger)
        {
            return Vec::new();
        }
        let Some(selected_quote) = self.quotes.get(&selected).copied() else {
            return Vec::new();
        };
        if selected_quote.observed > obs.observed
            || obs.observed - selected_quote.observed > self.config.spec.quote_max_age_us
        {
            return Vec::new();
        }
        self.intent(
            index,
            selected,
            Side::Buy,
            selected_quote.ask,
            logic::entry_quantity(self.config.spec.stake_usd, selected_quote.ask),
            ledger,
        )
    }
    fn handle_market_event(
        &mut self,
        event: &MarketEvent,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        match event {
            MarketEvent::Snapshot(s) if s.source_venue == Some(VenueId::POLYMARKET) => {
                let Some(&(index, _)) = self.tokens.get(&s.symbol) else {
                    return Vec::new();
                };
                if s.provider_identity
                    .as_ref()
                    .is_none_or(|id| id.market != self.config.spec.episodes[index].condition_id)
                {
                    self.bound_books.remove(&s.symbol);
                    self.quotes.remove(&s.symbol);
                    self.previous.remove(&index);
                    return Vec::new();
                }
                let Some(received) = s.timestamps.local_receive else {
                    return Vec::new();
                };
                match (s.bids.first(), s.asks.first()) {
                    (Some(b), Some(a))
                        if b.quantity.0 > Decimal::ZERO && a.quantity.0 > Decimal::ZERO =>
                    {
                        self.bound_books.insert(s.symbol.clone());
                        self.quote(
                            QuoteObservation {
                                token: &s.symbol,
                                bid: b.price.0,
                                ask: a.price.0,
                                observed: received.as_micros(),
                                sequence: s.sequence,
                            },
                            account,
                            ledger,
                        )
                    }
                    _ => {
                        self.bound_books.remove(&s.symbol);
                        self.quotes.remove(&s.symbol);
                        self.previous.remove(&index);
                        Vec::new()
                    }
                }
            }
            MarketEvent::Quote(q) if q.source_venue == Some(VenueId::POLYMARKET) => {
                if !self.bound_books.contains(&q.symbol)
                    || q.bid.quantity.0 <= Decimal::ZERO
                    || q.ask.quantity.0 <= Decimal::ZERO
                {
                    return Vec::new();
                }
                let Some(received) = q.timestamps.local_receive else {
                    return Vec::new();
                };
                self.quote(
                    QuoteObservation {
                        token: &q.symbol,
                        bid: q.bid.price.0,
                        ask: q.ask.price.0,
                        observed: received.as_micros(),
                        sequence: q.sequence,
                    },
                    account,
                    ledger,
                )
            }
            MarketEvent::Disconnect { source_venue, .. }
                if source_venue.is_none() || *source_venue == Some(VenueId::POLYMARKET) =>
            {
                self.reset_quotes();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
    fn reset_quotes(&mut self) {
        self.quotes.clear();
        self.bound_books.clear();
        self.previous.clear();
    }
    pub fn episodes(&self) -> &[BinaryEpisodeV1] {
        &self.config.spec.episodes
    }
}
impl Strategy for ProbabilityReversalStrategy {
    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        self.handle_market_event(event, account, None)
    }
    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        if let MarketEvent::Update(update) = event {
            if !self.bound_books.contains(&update.symbol) {
                return Vec::new();
            }
            let Some(book) = context
                .book
                .filter(|b| b.venue == VenueId::POLYMARKET && b.symbol == &update.symbol)
            else {
                return Vec::new();
            };
            let Some(received) = update.timestamps.local_receive else {
                return Vec::new();
            };
            let (Some(bid), Some(ask)) = (book.bid_prices.first(), book.ask_prices.first()) else {
                return Vec::new();
            };
            if book
                .bid_quantities
                .first()
                .is_none_or(|q| *q <= hft_core::FixedQuantity::ZERO)
                || book
                    .ask_quantities
                    .first()
                    .is_none_or(|q| *q <= hft_core::FixedQuantity::ZERO)
            {
                return Vec::new();
            }
            return self.quote(
                QuoteObservation {
                    token: &update.symbol,
                    bid: Decimal::new(bid.raw(), 6),
                    ask: Decimal::new(ask.raw(), 6),
                    observed: received.as_micros(),
                    sequence: book.sequence,
                },
                context.account,
                context.ledger,
            );
        }
        self.handle_market_event(event, context.account, context.ledger)
    }
    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }
    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        ledger: &dyn LedgerReadView,
    ) {
        match event {
            ExecutionEvent::Fill { order_id, .. } => {
                let Some(order) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if order.strategy_id != self.config.name
                    || !order.locally_admitted
                    || order.client_order_id.is_none()
                    || !self.tokens.contains_key(order.symbol)
                {
                    return;
                }
                if order.side == Side::Buy && self.counted_entry_orders.insert(order_id.clone()) {
                    self.daily_entries = self.daily_entries.saturating_add(1);
                }
                if order.side == Side::Sell && ledger.position_qty(order.symbol) <= Decimal::ZERO {
                    if let Some((index, _)) = self.tokens.get(order.symbol) {
                        self.retired.insert(*index);
                    }
                }
            }
            ExecutionEvent::OrderCompleted {
                order_id,
                total_filled,
                ..
            } => {
                let Some(order) = ledger.order_info_by_id(order_id) else {
                    return;
                };
                if order.strategy_id != self.config.name
                    || !order.locally_admitted
                    || order.client_order_id.is_none()
                    || !self.tokens.contains_key(order.symbol)
                {
                    return;
                }
                // Canonical ledger may report completion before the original
                // Fill notification. Count the accepted entry exactly once.
                if total_filled.0 > Decimal::ZERO
                    && order.side == Side::Buy
                    && self.counted_entry_orders.insert(order_id.clone())
                {
                    self.daily_entries = self.daily_entries.saturating_add(1);
                }
                if order.side == Side::Sell && ledger.position_qty(order.symbol) <= Decimal::ZERO {
                    if let Some((index, _)) = self.tokens.get(order.symbol) {
                        self.retired.insert(*index);
                    }
                }
            }
            _ => {}
        }
    }
    fn name(&self) -> &str {
        &self.config.name
    }
    fn supported_asset_classes(&self) -> &'static [AssetClass] {
        &[AssetClass::PredictionMarket]
    }
    fn intent_semantic_deadline(&self, intent: &OrderIntent) -> Option<Timestamp> {
        self.tokens
            .get(&intent.symbol)
            .map(|(index, _)| self.config.spec.episodes[*index].end_us)
    }
}
