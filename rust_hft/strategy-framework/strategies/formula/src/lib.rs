#![forbid(unsafe_code)]

use hft_core::{
    top5_book_features, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Top5BookFeatures,
    TOP5_DEPTH,
};
use hft_factor_dsl::model_program::{
    FrozenFactorModelV1, HorizonPositionAction, HorizonPositionState, PreparedFrozenFactorModel,
};
use hft_factor_dsl::{
    evaluate_live_formula_series, validate_live_formula, FactorAst, FactorDslError, FactorOperator,
    FactorTerminal, LiveEventDomain, LiveFormulaCapabilityError,
};
use ports::{
    AccountView, AggregatedBar, ExecutionEvent, L2BookView, LedgerReadView, MarketEvent,
    MarketSnapshot, OrderIntent, Strategy, StrategyContext, VenueSpec,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::collections::{BTreeSet, VecDeque};
use thiserror::Error;

#[derive(Debug, Clone)]
pub enum FormulaProgram {
    Formula(FactorAst),
    FrozenModel(Box<FrozenFactorModelV1>),
}

impl FormulaProgram {
    fn formula_ast(&self) -> Option<&FactorAst> {
        match self {
            Self::Formula(ast) => Some(ast),
            Self::FrozenModel(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FormulaStrategyConfig {
    pub name: String,
    pub symbol: Symbol,
    pub program: FormulaProgram,
    pub max_order_notional: Decimal,
    pub signal_threshold: f64,
    pub target_position: bool,
    pub evaluation_interval_millis: Option<u64>,
    pub target_venue: Option<hft_core::VenueId>,
    pub venue_spec: Option<VenueSpec>,
    pub cross_spread: Option<bool>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FormulaStrategyError {
    #[error("strategy name cannot be empty")]
    InvalidName,
    #[error("invalid frozen model program: {0}")]
    InvalidModelProgram(String),
    #[error("max_order_notional must be positive and finite")]
    InvalidMaxOrderNotional,
    #[error("signal_threshold must be nonnegative and finite")]
    InvalidSignalThreshold,
    #[error("target-position formulas require a positive evaluation interval")]
    InvalidEvaluationInterval,
    #[error("sealed target-position execution contract is invalid")]
    InvalidExecutionContract,
    #[error("invalid factor AST: {0}")]
    InvalidAst(#[from] FactorDslError),
    #[error("unsupported live operator: {0}")]
    UnsupportedOperator(String),
    #[error("unsupported live field: {0}")]
    UnsupportedField(String),
    #[error("formula mixes snapshot and bar fields")]
    MixedEventDomains,
    #[error("formula must reference a snapshot or bar field")]
    MissingEventDomain,
    #[error("formula constant is not a finite f64: {0}")]
    InvalidConstant(String),
    #[error("rolling window must be a positive integer no larger than 10000")]
    InvalidRollingWindow,
    #[error("live formula history exceeds {0} rows")]
    HistoryTooLong(usize),
    #[error("live formula exceeds {0} bounded evaluation steps")]
    EvaluationTooExpensive(usize),
    #[error("stateful formulas require target-position bucket evaluation")]
    StatefulFormulaRequiresTargetPosition,
}

#[derive(Debug)]
pub struct FormulaStrategy {
    horizon_pending_entry: Option<(u64, Option<hft_core::OrderId>, bool)>,
    horizon_state: HorizonPositionState,
    horizon_exit_pending: bool,
    config: FormulaStrategyConfig,
    prepared_model: Option<PreparedFrozenFactorModel>,
    domain: EventDomain,
    signal_state: SignalState,
    signal_initialized: bool,
    evaluation_interval_micros: Option<u64>,
    bucket_sample: Option<BucketSample>,
    next_bucket_micros: Option<u64>,
    last_consumed_observed_at: Option<u64>,
    pending_target: Option<PendingTarget>,
    target_position: Option<Decimal>,
    last_signal: Option<f64>,
    history_rows: usize,
    field_names: Vec<String>,
    history: VecDeque<Vec<f64>>,
}

impl FormulaStrategy {
    pub fn new(config: FormulaStrategyConfig) -> Result<Self, FormulaStrategyError> {
        if config.name.trim().is_empty() {
            return Err(FormulaStrategyError::InvalidName);
        }
        if config.max_order_notional <= Decimal::ZERO
            || !config
                .max_order_notional
                .to_f64()
                .is_some_and(f64::is_finite)
        {
            return Err(FormulaStrategyError::InvalidMaxOrderNotional);
        }
        if !config.signal_threshold.is_finite() || config.signal_threshold < 0.0 {
            return Err(FormulaStrategyError::InvalidSignalThreshold);
        }
        let evaluation_interval_micros = match config.evaluation_interval_millis {
            Some(interval) => Some(
                interval
                    .checked_mul(1_000)
                    .filter(|value| *value > 0)
                    .ok_or(FormulaStrategyError::InvalidEvaluationInterval)?,
            ),
            None => None,
        };
        if config.target_position && evaluation_interval_micros.is_none() {
            return Err(FormulaStrategyError::InvalidEvaluationInterval);
        }
        match (
            &config.target_venue,
            &config.venue_spec,
            config.cross_spread,
        ) {
            (None, None, None) => {}
            (Some(_), Some(spec), Some(_))
                if config.target_position
                    && !spec.name.trim().is_empty()
                    && spec.tick_size.0 > Decimal::ZERO
                    && spec.lot_size.0 > Decimal::ZERO
                    && spec.min_qty.0 > Decimal::ZERO
                    && spec.min_notional > Decimal::ZERO
                    && spec
                        .max_quantity
                        .is_none_or(|quantity| quantity.0 > Decimal::ZERO) => {}
            _ => return Err(FormulaStrategyError::InvalidExecutionContract),
        }
        let mut prepared_model = None;
        let (domain, history_rows, field_names) = match &config.program {
            FormulaProgram::Formula(ast) => {
                let (domain, rows) = validate_live_ast(ast)?;
                (domain, rows, formula_fields(ast))
            }
            FormulaProgram::FrozenModel(model) => {
                let prepared = model
                    .prepare()
                    .map_err(FormulaStrategyError::InvalidModelProgram)?;
                let model_venue = frozen_model_target_venue(model)
                    .ok_or(FormulaStrategyError::InvalidExecutionContract)?;
                if !config.target_position
                    || config.signal_threshold != 0.0
                    || config.evaluation_interval_millis != Some(model.observation_frequency_millis)
                    || config.symbol.as_str() != model.symbol
                    || config.target_venue != Some(model_venue)
                    || config.venue_spec.is_none()
                    || config.cross_spread != Some(model.cross_spread)
                {
                    return Err(FormulaStrategyError::InvalidExecutionContract);
                }
                let fields = model
                    .factors
                    .iter()
                    .flat_map(|factor| formula_fields(&factor.ast))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let history_rows = prepared.history_rows();
                prepared_model = Some(prepared);
                (EventDomain::Snapshot, history_rows, fields)
            }
        };
        if history_rows > 1 && !config.target_position {
            return Err(FormulaStrategyError::StatefulFormulaRequiresTargetPosition);
        }
        Ok(Self {
            horizon_pending_entry: None,
            horizon_state: HorizonPositionState::default(),
            horizon_exit_pending: false,
            config,
            prepared_model,
            domain,
            signal_state: SignalState::Neutral,
            signal_initialized: false,
            evaluation_interval_micros,
            bucket_sample: None,
            next_bucket_micros: None,
            last_consumed_observed_at: None,
            pending_target: None,
            target_position: None,
            last_signal: None,
            history_rows,
            field_names,
            history: VecDeque::with_capacity(history_rows),
        })
    }

    fn handle_disconnect(&mut self, event: &MarketEvent) -> bool {
        let MarketEvent::Disconnect {
            source_venue,
            symbol,
            ..
        } = event
        else {
            return false;
        };
        if self.config.target_position
            && symbol
                .as_ref()
                .is_none_or(|symbol| symbol == &self.config.symbol)
            && source_venue.is_none_or(|venue| {
                self.config
                    .target_venue
                    .is_none_or(|target| target == venue)
            })
        {
            self.reset_target_series();
        }
        true
    }

    fn reset_target_series(&mut self) {
        self.signal_state = SignalState::Neutral;
        self.signal_initialized = false;
        self.bucket_sample = None;
        self.next_bucket_micros = None;
        self.last_consumed_observed_at = None;
        self.pending_target = None;
        self.target_position = None;
        self.last_signal = None;
        self.history.clear();
    }

    fn normalize_target_price(&self, price: Decimal) -> Option<Decimal> {
        let price = if let Some(spec) = &self.config.venue_spec {
            (price / spec.tick_size.0).round() * spec.tick_size.0
        } else {
            price
        };
        (price > Decimal::ZERO).then_some(price)
    }

    fn normalize_target_quantity(&self, quantity: Decimal) -> Option<Decimal> {
        let quantity = if let Some(spec) = &self.config.venue_spec {
            (quantity / spec.lot_size.0).floor() * spec.lot_size.0
        } else {
            quantity
        };
        (quantity > Decimal::ZERO).then_some(quantity)
    }

    fn valid_target_order(&self, price: Decimal, quantity: Decimal) -> bool {
        self.config.venue_spec.as_ref().is_none_or(|spec| {
            quantity >= spec.min_qty.0
                && spec
                    .max_quantity
                    .is_none_or(|maximum| quantity <= maximum.0)
                && price
                    .checked_mul(quantity)
                    .is_some_and(|notional| notional >= spec.min_notional)
        })
    }

    fn target_price(&self, side: Side, best_bid: Decimal, best_ask: Decimal) -> Option<Decimal> {
        let price = match (self.config.cross_spread.unwrap_or(true), side) {
            (true, Side::Buy) | (false, Side::Sell) => best_ask,
            (true, Side::Sell) | (false, Side::Buy) => best_bid,
        };
        self.normalize_target_price(price)
    }

    fn record_bucket_sample(
        &mut self,
        timestamp: u64,
        fields: Vec<f64>,
        venue: hft_core::VenueId,
        best_bid: Decimal,
        best_ask: Decimal,
    ) {
        if self
            .config
            .target_venue
            .is_some_and(|target| target != venue)
        {
            return;
        }
        let Some(interval) = self.evaluation_interval_micros else {
            return;
        };
        if self
            .last_consumed_observed_at
            .is_some_and(|last| timestamp <= last)
            || self
                .bucket_sample
                .as_ref()
                .is_some_and(|sample| timestamp < sample.observed_at)
        {
            return;
        }
        self.bucket_sample = Some(BucketSample {
            observed_at: timestamp,
            bucket: timestamp / interval,
            fields,
            venue,
            best_bid,
            best_ask,
        });
        if self.next_bucket_micros.is_none() {
            let floor = timestamp - timestamp % interval;
            self.next_bucket_micros = Some(if timestamp.is_multiple_of(interval) {
                timestamp
            } else {
                floor.saturating_add(interval)
            });
        }
    }

    fn clocked_decision(&mut self, timestamp: u64) -> Option<BucketSample> {
        let interval = self.evaluation_interval_micros?;
        if !timestamp.is_multiple_of(interval) {
            return None;
        }
        let expected = self.next_bucket_micros?;
        if timestamp < expected {
            return None;
        }
        if timestamp > expected {
            self.reset_target_series();
            return None;
        }
        self.next_bucket_micros = Some(expected.saturating_add(interval));
        let sample = self.bucket_sample.as_ref()?;
        // A point-in-time sample may be received slightly before the bucket
        // boundary, but a sample from before the preceding boundary is stale.
        // Keep a future-dated sample for the next clock rather than trading on
        // data that could not have existed at this boundary.
        if sample.observed_at > timestamp {
            return None;
        }
        if sample.observed_at < expected.saturating_sub(interval)
            || self
                .last_consumed_observed_at
                .is_some_and(|last| sample.observed_at <= last)
        {
            self.bucket_sample = None;
            return None;
        }
        let mut decision = self.bucket_sample.take()?;
        self.last_consumed_observed_at = Some(decision.observed_at);
        decision.bucket = timestamp / interval;
        Some(decision)
    }

    fn sample_event(&self, event: &MarketEvent) -> Option<(Vec<f64>, Option<hft_core::VenueId>)> {
        match (self.domain, event) {
            (EventDomain::Snapshot, MarketEvent::Snapshot(snapshot))
                if snapshot.symbol == self.config.symbol =>
            {
                Some((
                    sample_fields(&self.field_names, |field| snapshot_value(snapshot, field))?,
                    snapshot.source_venue,
                ))
            }
            (EventDomain::Bar, MarketEvent::Bar(bar)) if bar.symbol == self.config.symbol => {
                Some((
                    sample_fields(&self.field_names, |field| bar_value(bar, field))?,
                    bar.source_venue,
                ))
            }
            _ => None,
        }
    }

    fn evaluate_event(&self, event: &MarketEvent) -> Option<(f64, Option<hft_core::VenueId>)> {
        let ast = self.config.program.formula_ast()?;
        match (self.domain, event) {
            (EventDomain::Snapshot, MarketEvent::Snapshot(snapshot))
                if snapshot.symbol == self.config.symbol =>
            {
                let signal = evaluate_ast(ast, &|field| snapshot_value(snapshot, field))?;
                Some((signal, snapshot.source_venue))
            }
            (EventDomain::Bar, MarketEvent::Bar(bar)) if bar.symbol == self.config.symbol => {
                let signal = evaluate_ast(ast, &|field| bar_value(bar, field))?;
                Some((signal, bar.source_venue))
            }
            _ => None,
        }
    }

    fn position_qty(&self, account: &AccountView, ledger: Option<&dyn LedgerReadView>) -> Decimal {
        match ledger {
            Some(view) => view.position_qty(&self.config.symbol),
            None => account
                .positions
                .get(&self.config.symbol)
                .map(|position| position.quantity.0)
                .unwrap_or(Decimal::ZERO),
        }
    }

    fn emit_signal(
        &mut self,
        signal: f64,
        target_venue: hft_core::VenueId,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
        executable_price: impl Fn(Side) -> Option<Decimal>,
        decision_bucket: Option<u64>,
    ) -> Vec<OrderIntent> {
        let next_state = if signal > self.config.signal_threshold {
            SignalState::Buy
        } else if signal < -self.config.signal_threshold {
            SignalState::Sell
        } else {
            SignalState::Neutral
        };
        if !self.config.target_position && next_state == SignalState::Neutral {
            self.signal_state = SignalState::Neutral;
            self.signal_initialized = true;
            return Vec::new();
        }
        if !self.config.target_position
            && self.signal_initialized
            && next_state == self.signal_state
        {
            return Vec::new();
        }
        if self.config.target_position
            && self
                .config
                .target_venue
                .is_some_and(|venue| venue != target_venue)
        {
            return Vec::new();
        }
        let mut target_position_before = None;
        let mut target_position_after = None;
        let (side, raw_quantity) = if self.config.target_position {
            let Some(decision_bucket) = decision_bucket else {
                return Vec::new();
            };
            let current = self.position_qty(account, ledger);
            let same_signal = self.signal_initialized
                && next_state == self.signal_state
                && (matches!(&self.config.program, FormulaProgram::Formula(_))
                    || self
                        .last_signal
                        .is_some_and(|last| last.to_bits() == signal.to_bits()));
            if self.config.cross_spread == Some(false) {
                if let Some(pending) = self.pending_target {
                    if current != pending.target_position {
                        // When canonical ledger is present, verify whether this strategy's GTC
                        // order is still open; if no open order remains, clear stale pending_target.
                        let still_open = ledger.is_none_or(|view| {
                            view.has_open_order_for_strategy_symbol(
                                &self.config.name,
                                &self.config.symbol,
                            )
                        });
                        if still_open {
                            return Vec::new();
                        }
                    }
                    self.pending_target = None;
                }
            } else if !same_signal {
                self.pending_target = None;
            }
            let target = if same_signal {
                self.target_position
            } else {
                None
            }
            .map_or_else(
                || match next_state {
                    SignalState::Neutral => Some(Decimal::ZERO),
                    SignalState::Buy | SignalState::Sell => {
                        let target_side = match next_state {
                            SignalState::Buy => Side::Buy,
                            SignalState::Sell => Side::Sell,
                            SignalState::Neutral => unreachable!(),
                        };
                        let price = executable_price(target_side)?;
                        let notional = match &self.config.program {
                            FormulaProgram::Formula(_) => self.config.max_order_notional,
                            FormulaProgram::FrozenModel(_) => self
                                .config
                                .max_order_notional
                                .checked_mul(Decimal::from_f64_retain(signal.abs().min(1.0))?)?,
                        };
                        let quantity = quantity_within_notional(notional, price)?;
                        let quantity = self.normalize_target_quantity(quantity)?;
                        Some(if next_state == SignalState::Buy {
                            quantity
                        } else {
                            -quantity
                        })
                    }
                },
                Some,
            );
            let Some(target) = target else {
                return Vec::new();
            };
            self.signal_state = next_state;
            self.signal_initialized = true;
            self.target_position = Some(target);
            self.last_signal = Some(signal);
            if same_signal && self.config.cross_spread != Some(false) {
                if let Some(pending) = self.pending_target {
                    if current == pending.target_position {
                        self.pending_target = None;
                        return Vec::new();
                    }
                    let has_open_order = ledger.is_some_and(|view| {
                        view.has_open_order_for_strategy_symbol(
                            &self.config.name,
                            &self.config.symbol,
                        )
                    });
                    if has_open_order
                        || (ledger.is_none()
                            && current == pending.position_before
                            && decision_bucket <= pending.emitted_bucket.saturating_add(1))
                    {
                        return Vec::new();
                    }
                    self.pending_target = None;
                }
            }
            target_position_before = Some(current);
            target_position_after = Some(target);
            let delta = target - current;
            if delta == Decimal::ZERO {
                self.pending_target = None;
                return Vec::new();
            }
            if delta > Decimal::ZERO {
                (Side::Buy, delta)
            } else {
                (Side::Sell, -delta)
            }
        } else {
            let side = match next_state {
                SignalState::Buy => Side::Buy,
                SignalState::Sell => Side::Sell,
                SignalState::Neutral => unreachable!(),
            };
            let Some(price) = executable_price(side).filter(|price| *price > Decimal::ZERO) else {
                return Vec::new();
            };
            let Some(quantity) = self
                .config
                .max_order_notional
                .checked_div(price)
                .filter(|quantity| *quantity > Decimal::ZERO)
            else {
                return Vec::new();
            };
            (side, quantity)
        };
        let Some(limit_price) = executable_price(side).filter(|price| *price > Decimal::ZERO)
        else {
            return Vec::new();
        };
        let raw_quantity = if self.config.target_position {
            let Some(max_quantity) =
                quantity_within_notional(self.config.max_order_notional, limit_price)
            else {
                return Vec::new();
            };
            let Some(quantity) = self.normalize_target_quantity(raw_quantity.min(max_quantity))
            else {
                return Vec::new();
            };
            quantity
        } else {
            raw_quantity
        };
        // Polymarket CLOB share sizes are signed with two decimal places. Round down before the
        // intent enters risk review so the adapter does not reject ordinary non-divisible prices
        // and the signed notional ceiling can never be increased by normalization.
        let quantity = if target_venue == hft_core::VenueId::POLYMARKET {
            raw_quantity.trunc_with_scale(2)
        } else {
            raw_quantity
        };
        if quantity <= Decimal::ZERO {
            return Vec::new();
        }
        if self.config.target_position && !self.valid_target_order(limit_price, quantity) {
            return Vec::new();
        }

        self.signal_state = next_state;
        self.signal_initialized = true;
        if let (Some(position_before), Some(target_position), Some(emitted_bucket)) = (
            target_position_before,
            target_position_after,
            decision_bucket,
        ) {
            self.pending_target = Some(PendingTarget {
                position_before,
                target_position,
                emitted_bucket,
            });
        }
        let time_in_force =
            if self.config.target_position && self.config.cross_spread == Some(false) {
                TimeInForce::GTC
            } else {
                TimeInForce::IOC
            };
        let mut intent = if target_venue == hft_core::VenueId::POLYMARKET {
            OrderIntent::prediction_market(
                ports::OrderIntentSpec {
                    symbol: self.config.symbol.clone(),
                    side,
                    quantity: Quantity(quantity),
                    order_type: OrderType::Limit,
                    price: Some(Price(limit_price)),
                    time_in_force,
                    strategy_id: self.config.name.clone(),
                },
                target_venue,
            )
        } else {
            OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: self.config.symbol.clone(),
                    side,
                    quantity: Quantity(quantity),
                    order_type: OrderType::Limit,
                    price: Some(Price(limit_price)),
                    time_in_force,
                    strategy_id: self.config.name.clone(),
                },
                Some(target_venue),
            )
        };
        if self.config.target_position {
            intent.product_type = match &self.config.program {
                FormulaProgram::FrozenModel(model) if model.market == "spot" => {
                    hft_core::ProductType::Spot
                }
                _ => hft_core::ProductType::Perp,
            };
        }
        vec![intent]
    }
    fn handle_market_event(
        &mut self,
        event: &MarketEvent,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        if self.handle_disconnect(event) {
            return Vec::new();
        }
        if self.config.target_position {
            let Some((fields, source_venue)) = self.sample_event(event) else {
                return Vec::new();
            };
            let Some(target_venue) = source_venue else {
                return Vec::new();
            };
            let (Some(best_bid), Some(best_ask)) = (
                executable_price(event, Side::Sell),
                executable_price(event, Side::Buy),
            ) else {
                return Vec::new();
            };
            let timestamp = event
                .timestamps()
                .and_then(|timestamps| timestamps.local_receive)
                .map(|timestamp| timestamp.as_micros())
                .unwrap_or_else(|| event_timestamp(event));
            self.record_bucket_sample(timestamp, fields, target_venue, best_bid, best_ask);
            return Vec::new();
        }
        let Some((signal, source_venue)) = self.evaluate_event(event) else {
            return Vec::new();
        };
        let Some(target_venue) = source_venue else {
            return Vec::new();
        };
        self.emit_signal(
            signal,
            target_venue,
            account,
            ledger,
            |side| executable_price(event, side),
            None,
        )
    }

    fn handle_clock(
        &mut self,
        timestamp: u64,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) -> Vec<OrderIntent> {
        let Some(decision) = self.clocked_decision(timestamp) else {
            return Vec::new();
        };
        self.history.push_back(decision.fields);
        while self.history.len() > self.history_rows {
            self.history.pop_front();
        }
        let holding = match &self.config.program {
            FormulaProgram::FrozenModel(model) => model.decision_policy.holding.clone(),
            _ => None,
        };
        let current_quantity = self.position_qty(account, ledger);
        let mut forced_exit = false;
        if let Some(policy) = &holding {
            if self.horizon_state.is_holding() {
                match self.horizon_state.advance(policy, timestamp, false, None) {
                    Ok(HorizonPositionAction::Hold(_)) => return Vec::new(),
                    Ok(HorizonPositionAction::Exit { .. }) => {
                        self.horizon_exit_pending = current_quantity != Decimal::ZERO;
                        forced_exit = true;
                    }
                    _ => return Vec::new(),
                }
            } else if self.horizon_exit_pending {
                if current_quantity != Decimal::ZERO {
                    forced_exit = true;
                } else {
                    self.horizon_exit_pending = false;
                }
            } else if current_quantity != Decimal::ZERO {
                // A new actor cannot adopt another position without its entry
                // clock. External execution remains a separate runtime contract.
                return Vec::new();
            }
            if !forced_exit {
                self.signal_initialized = false;
                self.target_position = None;
                self.last_signal = None;
            }
        }
        let signal = if forced_exit {
            Some(0.0)
        } else {
            match &self.config.program {
                FormulaProgram::Formula(ast) => {
                    evaluate_ast_history(ast, &self.field_names, &self.history)
                }
                FormulaProgram::FrozenModel(model) => self
                    .prepared_model
                    .as_ref()
                    .and_then(|prepared| {
                        prepared
                            .predict_from_history(self.history.len(), |row, field| {
                                let column =
                                    self.field_names.iter().position(|name| name == field)?;
                                self.history.get(row)?.get(column).copied()
                            })
                            .ok()
                    })
                    .and_then(|prediction| {
                        let bid = decision.best_bid.to_f64()?;
                        let ask = decision.best_ask.to_f64()?;
                        let spread_bps = (ask - bid) / ((ask + bid) * 0.5) * 10_000.0;
                        model
                            .target_position(
                                prediction,
                                self.last_signal.unwrap_or(0.0),
                                spread_bps,
                            )
                            .ok()
                    }),
            }
        };
        let Some(signal) = signal else {
            return Vec::new();
        };
        let mut entered = false;
        let signal = if let Some(policy) = &holding {
            if forced_exit {
                0.0
            } else {
                match self
                    .horizon_state
                    .advance(policy, timestamp, true, Some(signal))
                {
                    Ok(action) => {
                        entered = matches!(action, HorizonPositionAction::Enter(_));
                        action.target()
                    }
                    Err(_) => return Vec::new(),
                }
            }
        } else {
            signal
        };
        let buy_price = self.target_price(Side::Buy, decision.best_bid, decision.best_ask);
        let sell_price = self.target_price(Side::Sell, decision.best_bid, decision.best_ask);
        let intents = self.emit_signal(
            signal,
            decision.venue,
            account,
            ledger,
            |side| match side {
                Side::Buy => buy_price,
                Side::Sell => sell_price,
            },
            Some(decision.bucket),
        );
        if entered {
            if intents.is_empty() {
                let _ = self.horizon_state.reject_entry(timestamp);
            } else {
                self.horizon_pending_entry = Some((timestamp, None, false));
            }
        }
        intents
    }

    fn handle_execution_event(
        &mut self,
        event: &ExecutionEvent,
        account: &AccountView,
        ledger: Option<&dyn LedgerReadView>,
    ) {
        let is_flat = self.position_qty(account, ledger) == Decimal::ZERO;
        let Some((opened, order, filled)) = &mut self.horizon_pending_entry else {
            return;
        };
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                symbol,
                strategy_id,
                ..
            } if order.is_none()
                && symbol == &self.config.symbol
                && strategy_id == &self.config.name =>
            {
                *order = Some(order_id.clone());
            }
            ExecutionEvent::Fill {
                order_id, quantity, ..
            } if order.as_ref() == Some(order_id) && quantity.0 > Decimal::ZERO => {
                *filled = true;
            }
            ExecutionEvent::OrderCanceled { order_id, .. }
            | ExecutionEvent::OrderReject { order_id, .. }
                if order.as_ref() == Some(order_id) =>
            {
                if !*filled && is_flat {
                    let _ = self.horizon_state.reject_entry(*opened);
                    self.pending_target = None;
                    self.target_position = None;
                    self.signal_initialized = false;
                    self.last_signal = None;
                }
                self.horizon_pending_entry = None;
            }
            ExecutionEvent::OrderCompleted {
                order_id,
                total_filled,
                ..
            } if order.as_ref() == Some(order_id) => {
                if !*filled && total_filled.0 == Decimal::ZERO && is_flat {
                    let _ = self.horizon_state.reject_entry(*opened);
                    self.pending_target = None;
                    self.target_position = None;
                    self.signal_initialized = false;
                    self.last_signal = None;
                }
                self.horizon_pending_entry = None;
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventDomain {
    Snapshot,
    Bar,
}

fn frozen_model_target_venue(model: &FrozenFactorModelV1) -> Option<hft_core::VenueId> {
    match (model.venue.as_str(), model.market.as_str()) {
        ("binance", "spot") => Some(hft_core::VenueId::BINANCE_SPOT),
        ("binance", "usdm") => Some(hft_core::VenueId::BINANCE_FUTURES),
        _ => hft_core::VenueId::from_str(&model.venue),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalState {
    Neutral,
    Buy,
    Sell,
}

#[derive(Debug, Clone)]
struct BucketSample {
    observed_at: u64,
    bucket: u64,
    fields: Vec<f64>,
    venue: hft_core::VenueId,
    best_bid: Decimal,
    best_ask: Decimal,
}

#[derive(Debug, Clone, Copy)]
struct PendingTarget {
    position_before: Decimal,
    target_position: Decimal,
    emitted_bucket: u64,
}

impl Strategy for FormulaStrategy {
    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        self.handle_market_event(event, account, None)
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        if self.handle_disconnect(event) {
            return Vec::new();
        }
        if self.domain != EventDomain::Snapshot {
            return self.handle_market_event(event, context.account, context.ledger);
        }
        let event_symbol = match event {
            MarketEvent::Snapshot(snapshot) => &snapshot.symbol,
            MarketEvent::Update(update) => &update.symbol,
            MarketEvent::Quote(quote) if !self.config.target_position => &quote.symbol,
            _ => return Vec::new(),
        };
        if event_symbol != &self.config.symbol {
            return Vec::new();
        }
        let Some(book) = context
            .book
            .filter(|book| book.symbol == &self.config.symbol)
        else {
            if self.config.target_position {
                self.reset_target_series();
            }
            return Vec::new();
        };
        if self.config.target_position
            && self
                .config
                .target_venue
                .is_some_and(|target| target != book.venue)
        {
            return Vec::new();
        }
        let (Some(best_bid), Some(best_ask)) = (book.bid_prices.first(), book.ask_prices.first())
        else {
            if self.config.target_position {
                self.reset_target_series();
            }
            return Vec::new();
        };
        let best_bid = best_bid.0;
        let best_ask = best_ask.0;
        if self.config.target_position {
            let Some(fields) = sample_fields(&self.field_names, |field| book_value(book, field))
            else {
                self.reset_target_series();
                return Vec::new();
            };
            let timestamp = event
                .timestamps()
                .and_then(|timestamps| timestamps.local_receive)
                .map(|timestamp| timestamp.as_micros())
                .unwrap_or(book.timestamp);
            self.record_bucket_sample(timestamp, fields, book.venue, best_bid, best_ask);
            return Vec::new();
        }
        let Some(ast) = self.config.program.formula_ast() else {
            return Vec::new();
        };
        let Some(signal) = evaluate_book_formula(ast, book) else {
            return Vec::new();
        };
        self.emit_signal(
            signal,
            book.venue,
            context.account,
            context.ledger,
            |side| match side {
                Side::Buy => Some(best_ask),
                Side::Sell => Some(best_bid),
            },
            None,
        )
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        self.config
            .target_position
            .then_some(self.evaluation_interval_micros)
            .flatten()
    }

    fn on_clock(&mut self, timestamp: u64, account: &AccountView) -> Vec<OrderIntent> {
        self.handle_clock(timestamp, account, None)
    }

    fn on_clock_with_ledger(
        &mut self,
        timestamp: u64,
        ledger: &dyn LedgerReadView,
    ) -> Vec<OrderIntent> {
        self.handle_clock(timestamp, ledger.account(), Some(ledger))
    }

    fn on_execution_event(
        &mut self,
        event: &ExecutionEvent,
        account: &AccountView,
    ) -> Vec<OrderIntent> {
        self.handle_execution_event(event, account, None);
        Vec::new()
    }

    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        ledger: &dyn LedgerReadView,
    ) {
        self.handle_execution_event(event, ledger.account(), Some(ledger));
    }

    fn supported_asset_classes(&self) -> &'static [hft_core::AssetClass] {
        &[
            hft_core::AssetClass::Crypto,
            hft_core::AssetClass::PredictionMarket,
        ]
    }

    fn name(&self) -> &str {
        &self.config.name
    }
}

fn executable_price(event: &MarketEvent, side: Side) -> Option<Decimal> {
    let price = match (event, side) {
        (MarketEvent::Snapshot(snapshot), Side::Buy) => snapshot.asks.first()?.price.0,
        (MarketEvent::Snapshot(snapshot), Side::Sell) => snapshot.bids.first()?.price.0,
        (MarketEvent::Bar(bar), _) => bar.close.0,
        _ => return None,
    };
    (price > Decimal::ZERO).then_some(price)
}

fn event_timestamp(event: &MarketEvent) -> u64 {
    match event {
        MarketEvent::Snapshot(snapshot) => snapshot.timestamp,
        MarketEvent::Bar(bar) => bar.close_time,
        _ => 0,
    }
}

fn validate_live_ast(ast: &FactorAst) -> Result<(EventDomain, usize), FormulaStrategyError> {
    let capability = validate_live_formula(ast).map_err(|error| match error {
        LiveFormulaCapabilityError::InvalidAst(error) => FormulaStrategyError::InvalidAst(error),
        LiveFormulaCapabilityError::UnsupportedOperator(operator) => {
            FormulaStrategyError::UnsupportedOperator(operator)
        }
        LiveFormulaCapabilityError::UnsupportedField(field) => {
            FormulaStrategyError::UnsupportedField(field)
        }
        LiveFormulaCapabilityError::MixedEventDomains => FormulaStrategyError::MixedEventDomains,
        LiveFormulaCapabilityError::MissingEventDomain => FormulaStrategyError::MissingEventDomain,
        LiveFormulaCapabilityError::InvalidConstant(value) => {
            FormulaStrategyError::InvalidConstant(value)
        }
        LiveFormulaCapabilityError::InvalidRollingWindow => {
            FormulaStrategyError::InvalidRollingWindow
        }
        LiveFormulaCapabilityError::HistoryTooLong { max_rows } => {
            FormulaStrategyError::HistoryTooLong(max_rows)
        }
        LiveFormulaCapabilityError::EvaluationTooExpensive { max_steps } => {
            FormulaStrategyError::EvaluationTooExpensive(max_steps)
        }
    })?;
    Ok((
        match capability.event_domain {
            LiveEventDomain::Snapshot => EventDomain::Snapshot,
            LiveEventDomain::Bar => EventDomain::Bar,
        },
        capability.history_rows,
    ))
}

fn evaluate_ast(ast: &FactorAst, field_value: &impl Fn(&str) -> Option<f64>) -> Option<f64> {
    let value = match ast {
        FactorAst::Terminal(FactorTerminal::Field(field)) => field_value(field)?,
        FactorAst::Terminal(FactorTerminal::Constant(value)) => value.parse::<f64>().ok()?,
        FactorAst::Call { operator, args } => match operator {
            FactorOperator::Abs if args.len() == 1 => evaluate_ast(&args[0], field_value)?.abs(),
            FactorOperator::Log if args.len() == 1 => {
                let value = evaluate_ast(&args[0], field_value)?;
                if value <= 0.0 {
                    return None;
                }
                value.ln()
            }
            FactorOperator::IfElse if args.len() == 3 => {
                let condition = evaluate_ast(&args[0], field_value)?;
                let truthy = evaluate_ast(&args[1], field_value)?;
                let falsy = evaluate_ast(&args[2], field_value)?;
                if condition > 0.0 {
                    truthy
                } else {
                    falsy
                }
            }
            FactorOperator::Add
            | FactorOperator::Sub
            | FactorOperator::Mul
            | FactorOperator::Div
            | FactorOperator::GreaterThan
            | FactorOperator::LessThan
                if args.len() == 2 =>
            {
                let left = evaluate_ast(&args[0], field_value)?;
                let right = evaluate_ast(&args[1], field_value)?;
                match operator {
                    FactorOperator::Add => left + right,
                    FactorOperator::Sub => left - right,
                    FactorOperator::Mul => left * right,
                    FactorOperator::Div => {
                        if right == 0.0 {
                            return None;
                        }
                        left / right
                    }
                    FactorOperator::GreaterThan => f64::from(left > right),
                    FactorOperator::LessThan => f64::from(left < right),
                    _ => unreachable!(),
                }
            }
            _ => return None,
        },
    };
    value.is_finite().then_some(value)
}

fn formula_fields(ast: &FactorAst) -> Vec<String> {
    fn collect(ast: &FactorAst, fields: &mut BTreeSet<String>) {
        match ast {
            FactorAst::Terminal(FactorTerminal::Field(field)) => {
                fields.insert(field.clone());
            }
            FactorAst::Call { args, .. } => {
                args.iter().for_each(|arg| collect(arg, fields));
            }
            FactorAst::Terminal(FactorTerminal::Constant(_)) => {}
        }
    }

    let mut fields = BTreeSet::new();
    collect(ast, &mut fields);
    fields.into_iter().collect()
}

fn sample_fields(field_names: &[String], value: impl Fn(&str) -> Option<f64>) -> Option<Vec<f64>> {
    field_names.iter().map(|field| value(field)).collect()
}

fn snapshot_value(snapshot: &MarketSnapshot, field: &str) -> Option<f64> {
    let best_bid = snapshot.bids.first()?;
    let best_ask = snapshot.asks.first()?;
    let bid_price = decimal_to_f64(best_bid.price.0)?;
    let ask_price = decimal_to_f64(best_ask.price.0)?;
    let bid_size = decimal_to_f64(best_bid.quantity.0)?;
    let ask_size = decimal_to_f64(best_ask.quantity.0)?;
    if bid_price <= 0.0 || ask_price <= bid_price || bid_size <= 0.0 || ask_size <= 0.0 {
        return None;
    }
    let mid_price = (bid_price + ask_price) / 2.0;
    let spread = ask_price - bid_price;
    match field {
        "best_bid" => Some(bid_price),
        "best_ask" => Some(ask_price),
        "mid_price" => finite(mid_price),
        "spread" => finite(spread),
        "spread_bps" => finite(spread / mid_price * 10_000.0),
        "bid_size" => Some(bid_size),
        "ask_size" => Some(ask_size),
        "book_imbalance" => finite((bid_size - ask_size) / (bid_size + ask_size)),
        "bid_depth_top5" => Some(snapshot_top5(snapshot)?.bid_depth),
        "ask_depth_top5" => Some(snapshot_top5(snapshot)?.ask_depth),
        "book_imbalance_top5" => Some(snapshot_top5(snapshot)?.book_imbalance),
        "weighted_book_imbalance_top5" => Some(snapshot_top5(snapshot)?.weighted_book_imbalance),
        "near_depth_concentration_skew_top5" => {
            Some(snapshot_top5(snapshot)?.near_depth_concentration_skew)
        }
        "vwap_center_deviation_top5_bps" => {
            Some(snapshot_top5(snapshot)?.vwap_center_deviation_bps)
        }
        _ => None,
    }
}

fn snapshot_top5(snapshot: &MarketSnapshot) -> Option<Top5BookFeatures> {
    top5_book_features(
        snapshot.bids.iter().map(|level| {
            (
                decimal_to_f64(level.price.0).unwrap_or(f64::NAN),
                decimal_to_f64(level.quantity.0).unwrap_or(f64::NAN),
            )
        }),
        snapshot.asks.iter().map(|level| {
            (
                decimal_to_f64(level.price.0).unwrap_or(f64::NAN),
                decimal_to_f64(level.quantity.0).unwrap_or(f64::NAN),
            )
        }),
    )
}

fn book_value(book: L2BookView<'_>, field: &str) -> Option<f64> {
    let best_bid = book.bid_prices.first()?.to_f64()?;
    let best_ask = book.ask_prices.first()?.to_f64()?;
    let bid_size = book.bid_quantities.first()?.to_f64()?;
    let ask_size = book.ask_quantities.first()?.to_f64()?;
    if best_bid <= 0.0
        || best_ask <= best_bid
        || bid_size <= 0.0
        || ask_size <= 0.0
        || ![best_bid, best_ask, bid_size, ask_size]
            .into_iter()
            .all(f64::is_finite)
    {
        return None;
    }
    let mid_price = (best_bid + best_ask) * 0.5;
    let spread = best_ask - best_bid;
    match field {
        "best_bid" => Some(best_bid),
        "best_ask" => Some(best_ask),
        "mid_price" => Some(mid_price),
        "spread" => Some(spread),
        "spread_bps" => Some(spread / mid_price * 10_000.0),
        "bid_size" => Some(bid_size),
        "ask_size" => Some(ask_size),
        "book_imbalance" => Some((bid_size - ask_size) / (bid_size + ask_size)),
        "bid_depth_top5" => Some(book_top5(book)?.bid_depth),
        "ask_depth_top5" => Some(book_top5(book)?.ask_depth),
        "book_imbalance_top5" => Some(book_top5(book)?.book_imbalance),
        "weighted_book_imbalance_top5" => Some(book_top5(book)?.weighted_book_imbalance),
        "near_depth_concentration_skew_top5" => {
            Some(book_top5(book)?.near_depth_concentration_skew)
        }
        "vwap_center_deviation_top5_bps" => Some(book_top5(book)?.vwap_center_deviation_bps),
        _ => None,
    }
}

fn book_top5(book: L2BookView<'_>) -> Option<Top5BookFeatures> {
    if book.bid_prices.len() < TOP5_DEPTH || book.ask_prices.len() < TOP5_DEPTH {
        return None;
    }
    top5_book_features(
        book.bid_prices
            .iter()
            .copied()
            .zip(book.bid_quantities.iter().copied())
            .map(|(price, quantity)| {
                (
                    price.to_f64().unwrap_or(f64::NAN),
                    quantity.to_f64().unwrap_or(f64::NAN),
                )
            }),
        book.ask_prices
            .iter()
            .copied()
            .zip(book.ask_quantities.iter().copied())
            .map(|(price, quantity)| {
                (
                    price.to_f64().unwrap_or(f64::NAN),
                    quantity.to_f64().unwrap_or(f64::NAN),
                )
            }),
    )
}

fn evaluate_book_formula(ast: &FactorAst, book: L2BookView<'_>) -> Option<f64> {
    evaluate_ast(ast, &|field| book_value(book, field))
}

fn bar_value(bar: &AggregatedBar, field: &str) -> Option<f64> {
    if decimal_to_f64(bar.close.0)? <= 0.0 {
        return None;
    }
    match field {
        "open" => decimal_to_f64(bar.open.0),
        "high" => decimal_to_f64(bar.high.0),
        "low" => decimal_to_f64(bar.low.0),
        "close" => decimal_to_f64(bar.close.0),
        "volume" => decimal_to_f64(bar.volume.0),
        "trade_count" => Some(f64::from(bar.trade_count)),
        "bar_return" => {
            let open = decimal_to_f64(bar.open.0)?;
            if open == 0.0 {
                return None;
            }
            finite((decimal_to_f64(bar.close.0)? - open) / open)
        }
        _ => None,
    }
}

fn evaluate_ast_history(
    ast: &FactorAst,
    field_names: &[String],
    history: &VecDeque<Vec<f64>>,
) -> Option<f64> {
    evaluate_live_formula_series(ast, history.len(), |row, field| {
        let field_index = field_names
            .iter()
            .position(|candidate| candidate == field)?;
        history.get(row)?.get(field_index).copied()
    })
    .ok()?
    .last()
    .copied()
}

fn decimal_to_f64(value: Decimal) -> Option<f64> {
    finite(value.to_f64()?)
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

fn quantity_within_notional(notional: Decimal, price: Decimal) -> Option<Decimal> {
    let quantity = notional.checked_div(price)?;
    if quantity.checked_mul(price)? <= notional {
        return (quantity > Decimal::ZERO).then_some(quantity);
    }
    quantity
        .checked_sub(Decimal::new(1, quantity.scale()))
        .filter(|quantity| *quantity > Decimal::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{
        AssetClass, OrderType, Price, ProductType, Quantity, Side, TimeInForce, VenueId,
    };
    use ports::{AggregatedBar, BookLevel, L2BookView, MarketSnapshot, StrategyContext, TopOfBook};

    fn config(ast: FactorAst) -> FormulaStrategyConfig {
        FormulaStrategyConfig {
            name: "formula-test".to_string(),
            symbol: Symbol::from("BTCUSDT"),
            program: FormulaProgram::Formula(ast),
            max_order_notional: Decimal::from(100),
            signal_threshold: 0.1,
            target_position: false,
            evaluation_interval_millis: None,
            target_venue: None,
            venue_spec: None,
            cross_spread: None,
        }
    }

    fn sealed_target_config(ast: FactorAst) -> FormulaStrategyConfig {
        let mut target = config(ast);
        target.max_order_notional = Decimal::from(50);
        target.signal_threshold = f64::EPSILON;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        target.target_venue = Some(VenueId::BITGET);
        target.venue_spec = Some(VenueSpec {
            name: "BITGET".to_string(),
            tick_size: Price(Decimal::ONE),
            lot_size: Quantity(Decimal::new(1, 2)),
            min_qty: Quantity(Decimal::new(1, 2)),
            max_quantity: None,
            min_notional: Decimal::from(5),
            maker_fee_bps: None,
            taker_fee_bps: None,
            rate_limit: None,
        });
        target.cross_spread = Some(false);
        target
    }

    fn field(name: &str) -> FactorAst {
        FactorAst::Terminal(FactorTerminal::Field(name.to_string()))
    }

    fn constant(value: &str) -> FactorAst {
        FactorAst::Terminal(FactorTerminal::Constant(value.to_string()))
    }

    fn call(operator: FactorOperator, args: Vec<FactorAst>) -> FactorAst {
        FactorAst::call(operator, args).unwrap()
    }

    fn snapshot(bid_size: i64, ask_size: i64) -> MarketEvent {
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::from("BTCUSDT"),
            timestamp: 1,
            bids: vec![BookLevel {
                price: Price(Decimal::from(99)),
                quantity: Quantity(Decimal::from(bid_size)),
            }],
            asks: vec![BookLevel {
                price: Price(Decimal::from(101)),
                quantity: Quantity(Decimal::from(ask_size)),
            }],
            sequence: 1,
            source_venue: Some(VenueId::BITGET),
            timestamps: Default::default(),

            provider_identity: None,
            is_synthetic: false,
        })
    }

    fn snapshot_at(bid_size: i64, ask_size: i64, timestamp: u64) -> MarketEvent {
        let mut event = snapshot(bid_size, ask_size);
        let MarketEvent::Snapshot(snapshot) = &mut event else {
            unreachable!()
        };
        snapshot.timestamp = timestamp;
        event
    }

    fn bar(open: i64, close: i64) -> MarketEvent {
        MarketEvent::Bar(AggregatedBar {
            symbol: Symbol::from("BTCUSDT"),
            interval_ms: 60_000,
            open_time: 1,
            close_time: 2,
            open: Price(Decimal::from(open)),
            high: Price(Decimal::from(103)),
            low: Price(Decimal::from(97)),
            close: Price(Decimal::from(close)),
            volume: Quantity(Decimal::from(5)),
            quote_volume: None,
            trade_count: 10,
            source_venue: Some(VenueId::BINANCE_SPOT),
            timestamps: Default::default(),
        })
    }

    fn intents(strategy: &mut FormulaStrategy, event: &MarketEvent) -> Vec<OrderIntent> {
        strategy.on_market_event(event, &AccountView::default())
    }

    fn target_intents(
        strategy: &mut FormulaStrategy,
        event: &MarketEvent,
        account: &AccountView,
        clock: u64,
    ) -> Vec<OrderIntent> {
        assert!(strategy.on_market_event(event, account).is_empty());
        strategy.on_clock(clock, account)
    }

    fn frozen_model_config(market: &str) -> FormulaStrategyConfig {
        use hft_factor_dsl::model_program::{FrozenModelFactorV1, FROZEN_FACTOR_MODEL_SCHEMA_V1};
        use hft_model_runtime::model::{
            CexBaselineModelV1, CexDecisionCostsV1, CexSupervisedDecisionPolicyV2,
        };
        let mut target = sealed_target_config(field("book_imbalance"));
        target.signal_threshold = 0.0;
        target.program = FormulaProgram::FrozenModel(Box::new(FrozenFactorModelV1 {
            schema_version: FROZEN_FACTOR_MODEL_SCHEMA_V1.into(),
            symbol: "BTCUSDT".into(),
            venue: "bitget".into(),
            market: market.into(),
            observation_frequency_millis: 1_000,
            label_horizon_buckets: 5,
            factors: vec![FrozenModelFactorV1 {
                ast: field("book_imbalance"),
                negative: false,
            }],
            model: CexBaselineModelV1::Ridge {
                intercept: 0.0,
                means: vec![0.0],
                scales: vec![1.0],
                coefficients: vec![1.0],
            },
            decision_policy: CexSupervisedDecisionPolicyV2::prediction_identity_v2(),
            base_costs: CexDecisionCostsV1 {
                one_way_cost_bps: 2.5,
                funding_bps: 0.0,
            },
            cross_spread: false,
        }));
        target
    }

    #[test]
    fn frozen_horizon_canceled_entry_waits_for_its_own_receipt_then_retries() {
        let mut config = frozen_model_config("usdm");
        config.cross_spread = Some(true);
        let FormulaProgram::FrozenModel(model) = &mut config.program else {
            unreachable!()
        };
        model.cross_spread = true;
        model.decision_policy =
            hft_model_runtime::model::CexSupervisedDecisionPolicyV2::hold_to_horizon_v3(5000)
                .unwrap();
        let mut strategy = FormulaStrategy::new(config).unwrap();
        let account = AccountView::default();
        let first = target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 1_000_000),
            &account,
            1_000_000,
        );
        assert_eq!(first.len(), 1);
        strategy.on_execution_event(
            &ExecutionEvent::OrderCanceled {
                order_id: hft_core::OrderId("foreign".into()),
                timestamp: 1_500_000,
            },
            &account,
        );
        assert!(target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 2_000_000),
            &account,
            2_000_000
        )
        .is_empty());
        let id = hft_core::OrderId("owned".into());
        strategy.on_execution_event(
            &ExecutionEvent::OrderNew {
                order_id: id.clone(),
                client_order_id: None,
                account_id: None,
                symbol: first[0].symbol.clone(),
                side: first[0].side,
                quantity: first[0].quantity,
                requested_price: first[0].price,
                arrival_price: first[0].price,
                timestamp: 1_000_000,
                venue: first[0].target_venue,
                strategy_id: first[0].strategy_id.clone(),
            },
            &account,
        );
        strategy.on_execution_event(
            &ExecutionEvent::OrderCanceled {
                order_id: id,
                timestamp: 2_500_000,
            },
            &account,
        );
        assert_eq!(
            target_intents(
                &mut strategy,
                &snapshot_at(3, 1, 3_000_000),
                &account,
                3_000_000
            )
            .len(),
            1
        );
    }

    #[test]
    fn frozen_horizon_model_ignores_new_signals_and_exits_the_same_quantity() {
        for horizon in [5, 10, 30] {
            let mut config = frozen_model_config("usdm");
            config.cross_spread = Some(true);
            let FormulaProgram::FrozenModel(model) = &mut config.program else {
                unreachable!()
            };
            model.cross_spread = true;
            model.label_horizon_buckets = horizon;
            model.decision_policy =
                hft_model_runtime::model::CexSupervisedDecisionPolicyV2::hold_to_horizon_v3(
                    horizon as u64 * 1000,
                )
                .unwrap();
            let mut strategy = FormulaStrategy::new(config).unwrap();
            let mut account = AccountView::default();
            let entry = target_intents(
                &mut strategy,
                &snapshot_at(3, 1, 1_000_000),
                &account,
                1_000_000,
            );
            assert_eq!(entry.len(), 1);
            account.positions.insert(
                Symbol::from("BTCUSDT"),
                ports::Position {
                    symbol: Symbol::from("BTCUSDT"),
                    quantity: entry[0].quantity,
                    avg_price: Price(Decimal::from(101)),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
            );
            for second in 2..=horizon {
                let mut event = snapshot_at(1, 30, second as u64 * 1_000_000);
                let MarketEvent::Snapshot(book) = &mut event else {
                    unreachable!()
                };
                book.bids[0].price = Price(Decimal::from(110));
                book.asks[0].price = Price(Decimal::from(112));
                assert!(
                    target_intents(&mut strategy, &event, &account, second as u64 * 1_000_000)
                        .is_empty()
                );
            }
            let due = (horizon as u64 + 1) * 1_000_000;
            let exit = target_intents(&mut strategy, &snapshot_at(3, 1, due), &account, due);
            assert_eq!(exit.len(), 1);
            assert_eq!(exit[0].side, Side::Sell);
            assert_eq!(exit[0].quantity, entry[0].quantity);
            account.positions.clear();
            let next = target_intents(
                &mut strategy,
                &snapshot_at(3, 1, due + 1_000_000),
                &account,
                due + 1_000_000,
            );
            assert_eq!(next.len(), 1);
        }
    }

    #[test]
    fn frozen_model_sizes_fractional_targets_without_stacking_gtc_orders() {
        for (market, product) in [("usdm", ProductType::Perp), ("spot", ProductType::Spot)] {
            let mut strategy = FormulaStrategy::new(frozen_model_config(market)).unwrap();
            let account = AccountView::default();
            let first = target_intents(
                &mut strategy,
                &snapshot_at(3, 1, 1_000_000),
                &account,
                1_000_000,
            );
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].side, Side::Buy);
            assert_eq!(first[0].quantity.0, Decimal::new(25, 2));
            assert_eq!(first[0].product_type, product);
            let second = target_intents(
                &mut strategy,
                &snapshot_at(7, 1, 2_000_000),
                &account,
                2_000_000,
            );
            assert!(
                second.is_empty(),
                "a live GTC target must be reconciled before a new magnitude is emitted"
            );
        }
    }

    #[test]
    fn frozen_spot_model_bearish_target_flattens_inventory_without_shorting() {
        let mut strategy = FormulaStrategy::new(frozen_model_config("spot")).unwrap();
        let mut account = AccountView::default();
        account.positions.insert(
            Symbol::from("BTCUSDT"),
            ports::Position {
                symbol: Symbol::from("BTCUSDT"),
                quantity: Quantity(Decimal::new(25, 2)),
                avg_price: Price(Decimal::from(99)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );

        let orders = target_intents(
            &mut strategy,
            &snapshot_at(1, 3, 1_000_000),
            &account,
            1_000_000,
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].side, Side::Sell);
        assert_eq!(orders[0].quantity, Quantity(Decimal::new(25, 2)));
        assert_eq!(orders[0].product_type, ProductType::Spot);
    }

    #[test]
    fn frozen_model_hysteresis_resets_after_disconnect() {
        let mut config = frozen_model_config("usdm");
        let FormulaProgram::FrozenModel(model) = &mut config.program else {
            unreachable!()
        };
        model.decision_policy =
            hft_model_runtime::model::CexSupervisedDecisionPolicyV2::hysteretic_cost_aware_v2();
        model.base_costs.one_way_cost_bps = 2_000.0;
        let mut strategy = FormulaStrategy::new(config).unwrap();
        let account = AccountView::default();
        assert_eq!(
            target_intents(
                &mut strategy,
                &snapshot_at(7, 1, 1_000_000),
                &account,
                1_000_000
            )
            .len(),
            1
        );
        let retained = strategy.last_signal.unwrap();
        // 1/3 is below the entry edge (0.4), above the retention edge (0.2).
        target_intents(
            &mut strategy,
            &snapshot_at(2, 1, 2_000_000),
            &account,
            2_000_000,
        );
        assert_eq!(strategy.last_signal, Some(retained));
        strategy.on_market_event(
            &MarketEvent::Disconnect {
                reason: "new book generation".into(),
                source_venue: Some(VenueId::BITGET),
                symbol: Some(Symbol::from("BTCUSDT")),
                connection_started_at: None,
            },
            &account,
        );
        assert_eq!(strategy.last_signal, None);
        assert!(target_intents(
            &mut strategy,
            &snapshot_at(2, 1, 3_000_000),
            &account,
            3_000_000
        )
        .is_empty());
        assert_eq!(strategy.last_signal, Some(0.0));
    }

    #[test]
    fn frozen_model_rejects_instrument_and_contract_mismatch() {
        for field in ["symbol", "venue", "spread", "threshold", "clock"] {
            let mut config = frozen_model_config("usdm");
            match field {
                "symbol" => config.symbol = Symbol::new("ETHUSDT"),
                "venue" => config.target_venue = Some(VenueId::BYBIT),
                "spread" => config.cross_spread = Some(true),
                "threshold" => config.signal_threshold = 0.1,
                _ => config.evaluation_interval_millis = None,
            }
            assert!(FormulaStrategy::new(config).is_err(), "{field}");
        }
    }

    #[test]
    fn frozen_model_resolves_binance_market_to_dedicated_venue() {
        for (market, expected) in [
            ("spot", VenueId::BINANCE_SPOT),
            ("usdm", VenueId::BINANCE_FUTURES),
        ] {
            let mut config = frozen_model_config(market);
            let FormulaProgram::FrozenModel(model) = &mut config.program else {
                unreachable!()
            };
            model.venue = "binance".into();
            config.target_venue = Some(expected);
            config.venue_spec.as_mut().unwrap().name = expected.as_str().into();
            assert!(FormulaStrategy::new(config).is_ok(), "{market}");
        }

        let mut mismatched = frozen_model_config("usdm");
        let FormulaProgram::FrozenModel(model) = &mut mismatched.program else {
            unreachable!()
        };
        model.venue = "binance".into();
        mismatched.target_venue = Some(VenueId::BINANCE);
        mismatched.venue_spec.as_mut().unwrap().name = "BINANCE".into();
        assert!(matches!(
            FormulaStrategy::new(mismatched),
            Err(FormulaStrategyError::InvalidExecutionContract)
        ));
    }

    #[test]
    fn rejects_nonpositive_order_notional() {
        for value in [Decimal::ZERO, Decimal::NEGATIVE_ONE] {
            let mut config = config(field("best_bid"));
            config.max_order_notional = value;

            assert_eq!(
                FormulaStrategy::new(config).unwrap_err(),
                FormulaStrategyError::InvalidMaxOrderNotional
            );
        }
    }

    #[test]
    fn rejects_invalid_signal_threshold() {
        for value in [-0.1, f64::NAN, f64::INFINITY] {
            let mut config = config(field("best_bid"));
            config.signal_threshold = value;

            assert_eq!(
                FormulaStrategy::new(config).unwrap_err(),
                FormulaStrategyError::InvalidSignalThreshold
            );
        }
    }

    #[test]
    fn target_position_requires_a_positive_bucket_interval() {
        let mut target = config(field("book_imbalance"));
        target.target_position = true;

        assert_eq!(
            FormulaStrategy::new(target).unwrap_err(),
            FormulaStrategyError::InvalidEvaluationInterval
        );
    }

    #[test]
    fn rejects_wrong_arity() {
        let ast = FactorAst::Call {
            operator: FactorOperator::Add,
            args: vec![field("best_bid")],
        };

        assert!(matches!(
            FormulaStrategy::new(config(ast)),
            Err(FormulaStrategyError::InvalidAst(
                FactorDslError::ArityMismatch {
                    expected: 2,
                    actual: 1,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn rejects_unsupported_research_operators() {
        for operator in [
            FactorOperator::Rank,
            FactorOperator::Mean,
            FactorOperator::Std,
        ] {
            let name = operator.symbol().to_string();
            let args = (0..operator.arity()).map(|_| field("best_bid")).collect();
            let ast = FactorAst::Call { operator, args };

            assert_eq!(
                FormulaStrategy::new(config(ast)).unwrap_err(),
                FormulaStrategyError::UnsupportedOperator(name)
            );
        }
    }

    #[test]
    fn stateful_formula_requires_target_position_buckets() {
        for operator in [FactorOperator::ZScore, FactorOperator::Delta] {
            let ast = call(operator, vec![field("book_imbalance"), constant("20")]);
            assert_eq!(
                FormulaStrategy::new(config(ast)).unwrap_err(),
                FormulaStrategyError::StatefulFormulaRequiresTargetPosition
            );
        }
    }

    #[test]
    fn rejects_invalid_live_rolling_window() {
        let ast = call(
            FactorOperator::ZScore,
            vec![field("book_imbalance"), constant("0")],
        );
        let mut target = config(ast);
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);

        assert_eq!(
            FormulaStrategy::new(target).unwrap_err(),
            FormulaStrategyError::InvalidRollingWindow
        );
    }

    #[test]
    fn rejects_unknown_and_mixed_fields() {
        assert_eq!(
            FormulaStrategy::new(config(field("last_price"))).unwrap_err(),
            FormulaStrategyError::UnsupportedField("last_price".to_string())
        );

        let mixed = FactorAst::Call {
            operator: FactorOperator::Add,
            args: vec![field("best_bid"), field("close")],
        };
        assert_eq!(
            FormulaStrategy::new(config(mixed)).unwrap_err(),
            FormulaStrategyError::MixedEventDomains
        );
    }

    #[test]
    fn rejects_bad_constants_and_fieldless_formulas() {
        for value in ["not-a-number", "NaN", "inf"] {
            let ast = FactorAst::Call {
                operator: FactorOperator::Add,
                args: vec![field("best_bid"), constant(value)],
            };
            assert_eq!(
                FormulaStrategy::new(config(ast)).unwrap_err(),
                FormulaStrategyError::InvalidConstant(value.to_string())
            );
        }

        assert_eq!(
            FormulaStrategy::new(config(constant("1"))).unwrap_err(),
            FormulaStrategyError::MissingEventDomain
        );
    }

    #[test]
    fn evaluates_every_supported_field_on_its_event_domain() {
        for name in [
            "best_bid",
            "best_ask",
            "mid_price",
            "spread",
            "spread_bps",
            "bid_size",
            "ask_size",
            "book_imbalance",
        ] {
            let mut config = config(field(name));
            config.signal_threshold = 0.0;
            let mut strategy = FormulaStrategy::new(config).unwrap();
            assert_eq!(intents(&mut strategy, &snapshot(3, 1)).len(), 1, "{name}");
        }

        for name in [
            "open",
            "high",
            "low",
            "close",
            "volume",
            "trade_count",
            "bar_return",
        ] {
            let mut config = config(field(name));
            config.signal_threshold = 0.0;
            let mut strategy = FormulaStrategy::new(config).unwrap();
            assert_eq!(intents(&mut strategy, &bar(100, 102)).len(), 1, "{name}");
        }
    }

    #[test]
    fn snapshot_and_canonical_book_share_top5_feature_values() {
        let symbol = Symbol::from("BTCUSDT");
        let bid_prices = [100, 99, 98, 97, 96, 95];
        let ask_prices = [101, 102, 103, 104, 105, 106];
        let bid_quantities = [10, 8, 6, 4, 2, 1_000];
        let ask_quantities = [2, 4, 6, 8, 10, 1_000];
        let snapshot = MarketSnapshot {
            symbol: symbol.clone(),
            timestamp: 1,
            bids: bid_prices
                .into_iter()
                .zip(bid_quantities)
                .map(|(price, quantity)| BookLevel {
                    price: Price(Decimal::from(price)),
                    quantity: Quantity(Decimal::from(quantity)),
                })
                .collect(),
            asks: ask_prices
                .into_iter()
                .zip(ask_quantities)
                .map(|(price, quantity)| BookLevel {
                    price: Price(Decimal::from(price)),
                    quantity: Quantity(Decimal::from(quantity)),
                })
                .collect(),
            sequence: 1,
            source_venue: Some(VenueId::BITGET),
            timestamps: Default::default(),

            provider_identity: None,
            is_synthetic: false,
        };
        let exact_bid_prices = bid_prices.map(|value| Price(Decimal::from(value)));
        let exact_ask_prices = ask_prices.map(|value| Price(Decimal::from(value)));
        let exact_bid_quantities = bid_quantities.map(|value| Quantity(Decimal::from(value)));
        let exact_ask_quantities = ask_quantities.map(|value| Quantity(Decimal::from(value)));
        let book = L2BookView {
            symbol: &symbol,
            venue: VenueId::BITGET,
            timestamp: 1,
            sequence: 1,
            bid_prices: &exact_bid_prices,
            bid_quantities: &exact_bid_quantities,
            ask_prices: &exact_ask_prices,
            ask_quantities: &exact_ask_quantities,
            is_synthetic: false,
        };

        for (field, expected) in [
            ("bid_depth_top5", 30.0),
            ("ask_depth_top5", 30.0),
            ("book_imbalance_top5", 0.0),
            ("weighted_book_imbalance_top5", 2.0 / 9.0),
            ("near_depth_concentration_skew_top5", 0.4),
            ("vwap_center_deviation_top5_bps", 66.33499170812604),
            ("book_imbalance", 2.0 / 3.0),
        ] {
            let snapshot_value = snapshot_value(&snapshot, field).unwrap();
            let book_value = book_value(book, field).unwrap();
            let tolerance = if field == "vwap_center_deviation_top5_bps" {
                1e-12
            } else {
                f64::EPSILON
            };
            assert!((snapshot_value - expected).abs() < tolerance, "{field}");
            assert!((book_value - expected).abs() < tolerance, "{field}");
            assert!((snapshot_value - book_value).abs() < tolerance, "{field}");
        }

        let mut shallow_snapshot = snapshot.clone();
        shallow_snapshot.bids.truncate(4);
        assert!(snapshot_value(&shallow_snapshot, "book_imbalance_top5").is_none());
        let shallow_book = L2BookView {
            bid_prices: &exact_bid_prices[..4],
            bid_quantities: &exact_bid_quantities[..4],
            ask_prices: &exact_ask_prices[..4],
            ask_quantities: &exact_ask_quantities[..4],
            ..book
        };
        assert!(book_value(shallow_book, "book_imbalance_top5").is_none());
    }

    #[test]
    fn evaluates_live_supported_operators_and_emits_sized_spot_ioc() {
        let condition = call(
            FactorOperator::GreaterThan,
            vec![
                call(
                    FactorOperator::Abs,
                    vec![call(
                        FactorOperator::Sub,
                        vec![field("best_ask"), field("best_bid")],
                    )],
                ),
                constant("0"),
            ],
        );
        let truthy = call(
            FactorOperator::Mul,
            vec![
                call(
                    FactorOperator::Add,
                    vec![field("bid_size"), field("ask_size")],
                ),
                constant("0.5"),
            ],
        );
        let ast = call(
            FactorOperator::IfElse,
            vec![
                condition,
                truthy,
                call(
                    FactorOperator::LessThan,
                    vec![field("best_bid"), field("best_ask")],
                ),
            ],
        );
        let mut config = config(ast);
        config.signal_threshold = 1.0;
        let mut strategy = FormulaStrategy::new(config).unwrap();

        let orders = intents(&mut strategy, &snapshot(3, 1));
        assert_eq!(orders.len(), 1);
        let order = &orders[0];
        assert_eq!(order.symbol, Symbol::from("BTCUSDT"));
        assert_eq!(order.asset_class, AssetClass::Crypto);
        assert_eq!(order.product_type, ProductType::Spot);
        assert_eq!(order.side, Side::Buy);
        assert_eq!(
            order.quantity,
            Quantity(Decimal::from(100).checked_div(Decimal::from(101)).unwrap())
        );
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.price, Some(Price(Decimal::from(101))));
        assert_eq!(order.time_in_force, TimeInForce::IOC);
        assert_eq!(order.strategy_id, "formula-test");
        assert_eq!(order.target_venue, Some(VenueId::BITGET));
        assert_eq!(strategy.name(), "formula-test");
        assert_eq!(strategy.id(), "formula-test");
    }

    #[test]
    fn polymarket_book_emits_prediction_market_intent() {
        let mut config = config(field("book_imbalance"));
        config.symbol = Symbol::from("123456789");
        config.signal_threshold = 0.0;
        let mut strategy = FormulaStrategy::new(config).unwrap();
        let mut event = snapshot(3, 1);
        let MarketEvent::Snapshot(snapshot) = &mut event else {
            unreachable!();
        };
        snapshot.symbol = Symbol::from("123456789");
        snapshot.bids[0].price = Price(Decimal::new(60, 2));
        snapshot.asks[0].price = Price(Decimal::new(61, 2));
        snapshot.source_venue = Some(VenueId::POLYMARKET);

        let orders = intents(&mut strategy, &event);

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].asset_class, AssetClass::PredictionMarket);
        assert_eq!(orders[0].product_type, ProductType::PredictionMarket);
        assert_eq!(orders[0].target_venue, Some(VenueId::POLYMARKET));
        assert_eq!(orders[0].price, Some(Price(Decimal::new(61, 2))));
        assert_eq!(orders[0].quantity, Quantity(Decimal::new(16_393, 2)));
        assert_eq!(orders[0].quantity.0.scale(), 2);
        assert!(orders[0].quantity.0 * orders[0].price.unwrap().0 <= Decimal::from(100));
        assert!(strategy
            .supported_asset_classes()
            .contains(&AssetClass::PredictionMarket));
    }

    #[test]
    fn ignores_nonmatching_events_and_sizes_bars_at_close() {
        let mut config = config(field("bar_return"));
        config.signal_threshold = 0.01;
        let mut strategy = FormulaStrategy::new(config).unwrap();
        assert!(intents(&mut strategy, &snapshot(3, 1)).is_empty());

        let orders = intents(&mut strategy, &bar(100, 102));
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].side, Side::Buy);
        assert_eq!(
            orders[0].quantity,
            Quantity(Decimal::from(100).checked_div(Decimal::from(102)).unwrap())
        );
        assert_eq!(orders[0].order_type, OrderType::Limit);
        assert_eq!(orders[0].price, Some(Price(Decimal::from(102))));
        assert_eq!(orders[0].target_venue, Some(VenueId::BINANCE_SPOT));
    }

    #[test]
    fn requires_matching_symbol_and_source_venue() {
        let mut config = config(field("best_bid"));
        config.signal_threshold = 0.0;
        let mut strategy = FormulaStrategy::new(config).unwrap();
        let MarketEvent::Snapshot(mut event) = snapshot(3, 1) else {
            unreachable!()
        };

        event.symbol = Symbol::from("ETHUSDT");
        assert!(intents(&mut strategy, &MarketEvent::Snapshot(event.clone())).is_empty());
        event.symbol = Symbol::from("BTCUSDT");
        event.source_venue = None;
        assert!(intents(&mut strategy, &MarketEvent::Snapshot(event.clone())).is_empty());
        event.source_venue = Some(VenueId::BITGET);
        assert_eq!(
            intents(&mut strategy, &MarketEvent::Snapshot(event)).len(),
            1
        );
    }

    #[test]
    fn suppresses_same_side_until_a_neutral_signal() {
        let mut config = config(field("book_imbalance"));
        config.signal_threshold = 0.2;
        let mut strategy = FormulaStrategy::new(config).unwrap();
        let buy = snapshot(3, 1);

        assert_eq!(intents(&mut strategy, &buy).len(), 1);
        assert!(intents(&mut strategy, &buy).is_empty());
        assert!(intents(&mut strategy, &snapshot(1, 1)).is_empty());
        assert_eq!(intents(&mut strategy, &buy).len(), 1);
        assert_eq!(intents(&mut strategy, &snapshot(1, 3))[0].side, Side::Sell);
        assert!(intents(&mut strategy, &snapshot(1, 3)).is_empty());
    }

    #[test]
    fn target_position_mode_reverses_and_closes_with_position_deltas() {
        let long_quantity =
            quantity_within_notional(Decimal::from(50), Decimal::from(101)).unwrap();
        let mut account = AccountView::default();
        account.positions.insert(
            Symbol::from("BTCUSDT"),
            ports::Position {
                symbol: Symbol::from("BTCUSDT"),
                quantity: Quantity(long_quantity),
                avg_price: Price(Decimal::from(101)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        let mut target = config(field("book_imbalance"));
        target.max_order_notional = Decimal::from(50);
        target.signal_threshold = 0.2;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target.clone()).unwrap();

        let reversal = target_intents(
            &mut strategy,
            &snapshot_at(1, 3, 1_000_000),
            &account,
            1_000_000,
        );
        assert_eq!(reversal.len(), 1);
        assert_eq!(reversal[0].side, Side::Sell);
        assert_eq!(reversal[0].product_type, ProductType::Perp);
        assert_eq!(
            reversal[0].quantity.0,
            quantity_within_notional(Decimal::from(50), Decimal::from(99)).unwrap()
        );
        assert!(reversal[0].quantity.0 * reversal[0].price.unwrap().0 <= Decimal::from(50));

        let mut progressed = account.clone();
        progressed
            .positions
            .get_mut(&Symbol::from("BTCUSDT"))
            .unwrap()
            .quantity = Quantity(long_quantity - reversal[0].quantity.0);
        let remainder = target_intents(
            &mut strategy,
            &snapshot_at(1, 3, 2_000_000),
            &progressed,
            2_000_000,
        );
        assert_eq!(remainder.len(), 1);
        assert_eq!(remainder[0].side, Side::Sell);
        assert_eq!(remainder[0].quantity.0, long_quantity);
        assert!(remainder[0].quantity.0 * remainder[0].price.unwrap().0 <= Decimal::from(50));

        let mut rejected = FormulaStrategy::new(target.clone()).unwrap();
        assert_eq!(
            target_intents(
                &mut rejected,
                &snapshot_at(1, 3, 1_000_000),
                &account,
                1_000_000,
            )
            .len(),
            1
        );
        assert!(target_intents(
            &mut strategy,
            &snapshot_at(1, 3, 3_000_000),
            &progressed,
            3_000_000,
        )
        .is_empty());
        assert!(target_intents(
            &mut rejected,
            &snapshot_at(1, 3, 2_000_000),
            &account,
            2_000_000,
        )
        .is_empty());
        assert_eq!(
            target_intents(
                &mut rejected,
                &snapshot_at(1, 3, 3_000_000),
                &account,
                3_000_000,
            )
            .len(),
            1
        );

        let mut flipped = FormulaStrategy::new(target.clone()).unwrap();
        assert_eq!(
            target_intents(
                &mut flipped,
                &snapshot_at(3, 1, 1_000_000),
                &AccountView::default(),
                1_000_000,
            )
            .len(),
            1
        );
        assert_eq!(
            target_intents(
                &mut flipped,
                &snapshot_at(1, 3, 2_000_000),
                &AccountView::default(),
                2_000_000,
            )[0]
            .side,
            Side::Sell
        );

        let mut strategy = FormulaStrategy::new(target).unwrap();
        let close = target_intents(
            &mut strategy,
            &snapshot_at(1, 1, 1_000_000),
            &account,
            1_000_000,
        );
        assert_eq!(close.len(), 1);
        assert_eq!(close[0].side, Side::Sell);
        assert_eq!(close[0].quantity.0, long_quantity);
    }

    #[test]
    fn target_position_evaluates_causal_zscore_on_bucket_history() {
        let ast = call(
            FactorOperator::ZScore,
            vec![field("book_imbalance"), constant("2")],
        );
        let mut target = config(ast);
        target.signal_threshold = f64::EPSILON;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target).unwrap();
        let account = AccountView::default();

        assert!(target_intents(
            &mut strategy,
            &snapshot_at(1, 3, 1_000_000),
            &account,
            1_000_000,
        )
        .is_empty());
        let orders = target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 2_000_000),
            &account,
            2_000_000,
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].side, Side::Buy);
    }

    #[test]
    fn target_position_does_not_record_foreign_venue_history() {
        let ast = call(
            FactorOperator::ZScore,
            vec![field("book_imbalance"), constant("2")],
        );
        let mut strategy = FormulaStrategy::new(sealed_target_config(ast)).unwrap();
        let account = AccountView::default();
        let mut foreign = snapshot_at(1, 3, 1_000_000);
        let MarketEvent::Snapshot(snapshot) = &mut foreign else {
            unreachable!()
        };
        snapshot.source_venue = Some(VenueId::BINANCE_SPOT);

        assert!(target_intents(&mut strategy, &foreign, &account, 1_000_000).is_empty());
        assert!(target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 2_000_000),
            &account,
            2_000_000,
        )
        .is_empty());
    }

    #[test]
    fn target_position_uses_the_last_point_in_time_book_before_each_bucket() {
        let mut target = config(field("book_imbalance"));
        target.max_order_notional = Decimal::from(50);
        target.signal_threshold = f64::EPSILON;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target).unwrap();
        let account = AccountView::default();

        assert!(strategy
            .on_market_event(&snapshot_at(3, 1, 100_000), &account)
            .is_empty());
        assert!(strategy
            .on_market_event(&snapshot_at(1, 3, 900_000), &account)
            .is_empty());
        let boundary = strategy.on_clock(1_000_000, &account);
        assert_eq!(boundary.len(), 1);
        assert_eq!(boundary[0].side, Side::Sell);
    }

    #[test]
    fn target_position_requires_a_fresh_book_for_each_clock_bucket() {
        let mut target = config(field("book_imbalance"));
        target.max_order_notional = Decimal::from(50);
        target.signal_threshold = f64::EPSILON;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target).unwrap();
        let account = AccountView::default();

        assert!(strategy
            .on_market_event(&snapshot_at(3, 1, 100_000), &account)
            .is_empty());
        assert_eq!(strategy.on_clock(1_000_000, &account).len(), 1);
        assert!(strategy.on_clock(2_000_000, &account).is_empty());
        assert!(strategy
            .on_market_event(&snapshot_at(1, 3, 2_100_000), &account)
            .is_empty());
        assert_eq!(strategy.on_clock(3_000_000, &account).len(), 1);
    }

    #[test]
    fn invalid_target_book_clears_the_cached_bucket_sample() {
        let mut target = config(field("weighted_book_imbalance_top5"));
        target.max_order_notional = Decimal::from(50);
        target.signal_threshold = f64::EPSILON;
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target).unwrap();
        let account = AccountView::default();
        let symbol = Symbol::from("BTCUSDT");
        let bid_prices = [100, 99, 98, 97, 96].map(|value| Price(Decimal::from(value)));
        let ask_prices = [101, 102, 103, 104, 105].map(|value| Price(Decimal::from(value)));
        let bid_quantities = [10, 8, 6, 4, 2].map(|value| Quantity(Decimal::from(value)));
        let ask_quantities = [2, 4, 6, 8, 10].map(|value| Quantity(Decimal::from(value)));
        let book = |timestamp, depth| L2BookView {
            symbol: &symbol,
            venue: VenueId::BITGET,
            timestamp,
            sequence: 1,
            bid_prices: &bid_prices[..depth],
            bid_quantities: &bid_quantities[..depth],
            ask_prices: &ask_prices[..depth],
            ask_quantities: &ask_quantities[..depth],
            is_synthetic: false,
        };

        assert!(strategy
            .on_market_event_with_context(
                &snapshot_at(3, 1, 100_000),
                &StrategyContext {
                    account: &account,
                    book: Some(book(100_000, 5)),
                    ledger: None,
                },
            )
            .is_empty());
        assert!(strategy
            .on_market_event_with_context(
                &snapshot_at(3, 1, 900_000),
                &StrategyContext {
                    account: &account,
                    book: Some(book(900_000, 4)),
                    ledger: None,
                },
            )
            .is_empty());
        assert!(strategy.on_clock(1_000_000, &account).is_empty());

        assert!(strategy
            .on_market_event_with_context(
                &snapshot_at(3, 1, 1_100_000),
                &StrategyContext {
                    account: &account,
                    book: Some(book(1_100_000, 5)),
                    ledger: None,
                },
            )
            .is_empty());
        assert_eq!(strategy.on_clock(2_000_000, &account).len(), 1);
    }

    #[test]
    fn sealed_target_orders_use_maker_price_step_size_and_minimum_notional() {
        let mut strategy = FormulaStrategy::new(sealed_target_config(field("book_imbalance")))
            .expect("valid sealed target strategy");

        let order = target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 1_000_000),
            &AccountView::default(),
            1_000_000,
        )[0]
        .clone();
        assert_eq!(order.side, Side::Buy);
        assert_eq!(order.price, Some(Price(Decimal::from(99))));
        assert_eq!(order.quantity, Quantity(Decimal::new(50, 2)));
        assert_eq!(order.time_in_force, TimeInForce::GTC);

        let mut dust = AccountView::default();
        dust.positions.insert(
            Symbol::from("BTCUSDT"),
            ports::Position {
                symbol: Symbol::from("BTCUSDT"),
                quantity: Quantity(Decimal::new(4, 2)),
                avg_price: Price(Decimal::from(99)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        assert!(target_intents(
            &mut strategy,
            &snapshot_at(1, 1, 2_000_000),
            &dust,
            2_000_000,
        )
        .is_empty());
    }

    #[test]
    fn attained_target_does_not_rebalance_when_the_quote_changes() {
        let mut strategy = FormulaStrategy::new(sealed_target_config(field("book_imbalance")))
            .expect("valid sealed target strategy");
        let first = target_intents(
            &mut strategy,
            &snapshot_at(3, 1, 1_000_000),
            &AccountView::default(),
            1_000_000,
        );
        let mut filled = AccountView::default();
        filled.positions.insert(
            Symbol::from("BTCUSDT"),
            ports::Position {
                symbol: Symbol::from("BTCUSDT"),
                quantity: first[0].quantity,
                avg_price: first[0].price.unwrap(),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        let MarketEvent::Snapshot(mut changed_quote) = snapshot_at(3, 1, 2_000_000) else {
            unreachable!()
        };
        changed_quote.bids[0].price = Price(Decimal::from(109));
        changed_quote.asks[0].price = Price(Decimal::from(111));

        assert!(target_intents(
            &mut strategy,
            &MarketEvent::Snapshot(changed_quote),
            &filled,
            2_000_000,
        )
        .is_empty());
    }

    #[test]
    fn target_series_resets_on_disconnect() {
        let mut target = config(field("book_imbalance"));
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut strategy = FormulaStrategy::new(target).unwrap();
        let account = AccountView::default();

        assert!(strategy
            .on_market_event(&snapshot_at(3, 1, 100_000), &account)
            .is_empty());
        assert!(strategy
            .on_market_event(
                &MarketEvent::Disconnect {
                    reason: "depth generation invalidated".to_string(),
                    source_venue: Some(VenueId::BITGET),
                    symbol: Some(Symbol::from("BTCUSDT")),
                    connection_started_at: None,
                },
                &account,
            )
            .is_empty());
        assert!(strategy
            .on_market_event(&snapshot_at(1, 3, 1_100_000), &account)
            .is_empty());
        assert_eq!(strategy.on_clock(2_000_000, &account)[0].side, Side::Sell);
    }

    #[test]
    fn target_series_ignores_book_ticker_overlays() {
        let mut strategy = FormulaStrategy::new(sealed_target_config(field("book_imbalance")))
            .expect("valid sealed target strategy");
        let symbol = Symbol::from("BTCUSDT");
        let bid_prices = [Price(Decimal::from(99))];
        let bid_quantities = [Quantity(Decimal::from(3))];
        let ask_prices = [Price(Decimal::from(101))];
        let ask_quantities = [Quantity(Decimal::ONE)];
        let account = AccountView::default();
        let context = StrategyContext {
            account: &account,
            book: Some(L2BookView {
                symbol: &symbol,
                venue: VenueId::BITGET,
                timestamp: 1_000_000,
                sequence: 2,
                bid_prices: &bid_prices,
                bid_quantities: &bid_quantities,
                ask_prices: &ask_prices,
                ask_quantities: &ask_quantities,
                is_synthetic: false,
            }),
            ledger: None,
        };
        let quote = MarketEvent::Quote(TopOfBook {
            symbol: symbol.clone(),
            timestamp: 1_000_000,
            sequence: 2,
            bid: BookLevel {
                price: Price(Decimal::from(99)),
                quantity: Quantity(Decimal::from(3)),
            },
            ask: BookLevel {
                price: Price(Decimal::from(101)),
                quantity: Quantity(Decimal::ONE),
            },
            source_venue: Some(VenueId::BITGET),
            timestamps: Default::default(),
        });
        assert!(strategy
            .on_market_event_with_context(&quote, &context)
            .is_empty());

        let update = MarketEvent::Update(ports::BookUpdate {
            symbol: symbol.clone(),
            timestamp: 1_000_000,
            bids: Vec::new(),
            asks: Vec::new(),
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(VenueId::BITGET),
            timestamps: Default::default(),
            is_synthetic: false,
        });
        assert!(strategy
            .on_market_event_with_context(&update, &context)
            .is_empty());
        assert_eq!(strategy.on_clock(1_000_000, &account).len(), 1);
    }

    #[test]
    fn unsupported_or_invalid_arithmetic_and_empty_books_fail_closed() {
        for (ast, operator) in [
            (
                call(
                    FactorOperator::Div,
                    vec![
                        field("best_bid"),
                        call(
                            FactorOperator::Sub,
                            vec![field("ask_size"), field("ask_size")],
                        ),
                    ],
                ),
                "/",
            ),
            (
                call(
                    FactorOperator::Log,
                    vec![call(
                        FactorOperator::Sub,
                        vec![field("best_bid"), field("best_ask")],
                    )],
                ),
                "log",
            ),
        ] {
            assert_eq!(
                FormulaStrategy::new(config(ast)).unwrap_err(),
                FormulaStrategyError::UnsupportedOperator(operator.to_string())
            );
        }

        let mut strategy = FormulaStrategy::new(config(call(
            FactorOperator::Mul,
            vec![field("best_bid"), constant("1e308")],
        )))
        .unwrap();
        assert!(intents(&mut strategy, &snapshot(3, 1)).is_empty());

        let mut strategy = FormulaStrategy::new(config(field("best_bid"))).unwrap();
        let MarketEvent::Snapshot(mut empty) = snapshot(3, 1) else {
            unreachable!()
        };
        empty.bids.clear();
        assert!(intents(&mut strategy, &MarketEvent::Snapshot(empty.clone())).is_empty());
        empty.bids.push(BookLevel {
            price: Price(Decimal::from(99)),
            quantity: Quantity(Decimal::from(3)),
        });
        empty.asks.clear();
        assert!(intents(&mut strategy, &MarketEvent::Snapshot(empty)).is_empty());

        let MarketEvent::Snapshot(mut crossed) = snapshot(3, 1) else {
            unreachable!()
        };
        crossed.bids[0].price = Price(Decimal::from(102));
        assert!(intents(&mut strategy, &MarketEvent::Snapshot(crossed)).is_empty());
    }

    #[test]
    fn canonical_lob_delta_evaluates_snapshot_domain_formula() {
        let mut strategy =
            FormulaStrategy::new(config(field("book_imbalance"))).expect("valid strategy");
        let symbol = Symbol::from("BTCUSDT");
        let bid_prices = [Price(Decimal::from(99))];
        let bid_quantities = [Quantity(Decimal::from(3))];
        let ask_prices = [Price(Decimal::from(101))];
        let ask_quantities = [Quantity(Decimal::ONE)];
        let account = AccountView::default();
        let context = StrategyContext {
            account: &account,
            book: Some(L2BookView {
                symbol: &symbol,
                venue: VenueId::BITGET,
                timestamp: 1_000_000,
                sequence: 2,
                bid_prices: &bid_prices,
                bid_quantities: &bid_quantities,
                ask_prices: &ask_prices,
                ask_quantities: &ask_quantities,
                is_synthetic: false,
            }),
            ledger: None,
        };
        let event = MarketEvent::Update(ports::BookUpdate {
            symbol: symbol.clone(),
            timestamp: 1_000_000,
            bids: vec![BookLevel {
                price: Price(Decimal::from(99)),
                quantity: Quantity(Decimal::from(3)),
            }],
            asks: Vec::new(),
            first_sequence: Some(2),
            sequence: 2,
            is_snapshot: false,
            source_venue: Some(VenueId::BITGET),
            timestamps: Default::default(),
            is_synthetic: false,
        });

        let orders = strategy.on_market_event_with_context(&event, &context);

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].side, Side::Buy);
        assert_eq!(orders[0].price, Some(Price(Decimal::from(101))));
        assert_eq!(orders[0].target_venue, Some(VenueId::BITGET));

        let mut target = config(field("book_imbalance"));
        target.target_position = true;
        target.evaluation_interval_millis = Some(1_000);
        let mut target = FormulaStrategy::new(target).unwrap();
        assert!(target
            .on_market_event_with_context(&event, &context)
            .is_empty());
        let orders = target.on_clock(1_000_000, &account);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].product_type, ProductType::Perp);
    }

    #[test]
    fn ledger_read_view_gates_and_releases_pending_target_for_gtc_and_ioc() {
        struct MockFormulaLedger {
            account: AccountView,
            open_for_strategy: bool,
            strategy_name: String,
            symbol: Symbol,
        }
        impl LedgerReadView for MockFormulaLedger {
            fn account(&self) -> &AccountView {
                &self.account
            }
            fn order_id_for_client(&self, _client_order_id: &str) -> Option<&hft_core::OrderId> {
                None
            }
            fn order_info_by_id(
                &self,
                _order_id: &hft_core::OrderId,
            ) -> Option<ports::LedgerOrderSummary<'_>> {
                None
            }
            fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
                self.open_for_strategy && symbol == &self.symbol
            }
            fn has_open_order_for_strategy_symbol(
                &self,
                strategy_id: &str,
                symbol: &Symbol,
            ) -> bool {
                self.open_for_strategy
                    && strategy_id == self.strategy_name
                    && symbol == &self.symbol
            }
        }

        // 1. GTC (cross_spread == Some(false)): blocks while open in ledger, retries once cleared.
        let mut gtc = FormulaStrategy::new(sealed_target_config(field("book_imbalance")))
            .expect("valid sealed target strategy");
        let mut ledger = MockFormulaLedger {
            account: AccountView::default(),
            open_for_strategy: false,
            strategy_name: gtc.name().to_string(),
            symbol: Symbol::from("BTCUSDT"),
        };
        let _ = gtc.on_market_event(&snapshot_at(3, 1, 1_000_000), &ledger.account);
        let first = gtc.on_clock_with_ledger(1_000_000, &ledger);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].time_in_force, TimeInForce::GTC);

        ledger.open_for_strategy = true;
        let _ = gtc.on_market_event(&snapshot_at(3, 1, 2_000_000), &ledger.account);
        assert!(
            gtc.on_clock_with_ledger(2_000_000, &ledger).is_empty(),
            "open GTC order in LedgerReadView must prevent stacking"
        );

        ledger.open_for_strategy = false;
        let _ = gtc.on_market_event(&snapshot_at(3, 1, 3_000_000), &ledger.account);
        let retried = gtc.on_clock_with_ledger(3_000_000, &ledger);
        assert_eq!(
            retried.len(),
            1,
            "once LedgerReadView shows no open GTC order, pending_target must clear and retry"
        );

        // 2. IOC (cross_spread == Some(true)): reads authoritative ledger position & open-order flag.
        let mut ioc_cfg = sealed_target_config(field("book_imbalance"));
        ioc_cfg.cross_spread = Some(true);
        let mut ioc = FormulaStrategy::new(ioc_cfg).expect("valid IOC target strategy");
        ledger.open_for_strategy = false;
        let _ = ioc.on_market_event(&snapshot_at(3, 1, 1_000_000), &ledger.account);
        let ioc_first = ioc.on_clock_with_ledger(1_000_000, &ledger);
        assert_eq!(ioc_first.len(), 1);
        assert_eq!(ioc_first[0].time_in_force, TimeInForce::IOC);

        // While open in ledger, next bucket does not stack; once closed/unfilled, retries immediately!
        ledger.open_for_strategy = true;
        let _ = ioc.on_market_event(&snapshot_at(3, 1, 2_000_000), &ledger.account);
        assert!(ioc.on_clock_with_ledger(2_000_000, &ledger).is_empty());

        ledger.open_for_strategy = false;
        let _ = ioc.on_market_event(&snapshot_at(3, 1, 3_000_000), &ledger.account);
        let ioc_retry = ioc.on_clock_with_ledger(3_000_000, &ledger);
        assert_eq!(ioc_retry.len(), 1);
    }

    #[test]
    fn rejects_empty_strategy_name() {
        let mut empty = config(field("book_imbalance"));
        empty.name = String::new();
        assert_eq!(
            FormulaStrategy::new(empty).unwrap_err(),
            FormulaStrategyError::InvalidName
        );
        let mut whitespace = config(field("book_imbalance"));
        whitespace.name = "   ".to_string();
        assert_eq!(
            FormulaStrategy::new(whitespace).unwrap_err(),
            FormulaStrategyError::InvalidName
        );
    }
}
