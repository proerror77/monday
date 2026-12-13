mod book_matching;
mod burst_and_math;
mod l2_queue_dedup;
mod l2_queue_model;
mod types;
mod virtual_clock;
mod virtual_l2_queue;
mod virtual_matching;
mod virtual_orders;
mod wall_l2_queue;

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};

use async_trait::async_trait;
use engine::aggregation::MarketView;
use futures::StreamExt;
use hft_core::{
    BookBudget, HftError, InstrumentPrecision, OrderId, OrderType, Price, Quantity, Symbol,
    TimeInForce, Timestamp, VenueId, VenueSymbol,
};
use ports::{
    BoxStream, ConnectionHealth, ExecutionClient, ExecutionEvent, HftResult, MarketEvent,
    OpenOrder, OrderIntent, OrderIntentEnvelope, OrderStatus,
};
use rust_decimal::Decimal;
use tokio::{
    sync::{
        broadcast,
        mpsc::{channel, Receiver, Sender},
        Mutex,
    },
    task::JoinHandle,
    time::{Duration, Instant},
};
use tokio_stream::wrappers::ReceiverStream;

use book_matching::{displayed_snapshot, valid_book};
use burst_and_math::{
    apply_position_fill, compute_fee_usd, compute_partial_fill_delta_from_input,
    instant_to_clock_us, reduce_only_allowed_qty, PartialFillInput, SymbolBurstState,
};
use l2_queue_model::L2OrderQueueState;
pub use l2_queue_model::{QueueVisibility, RecentJoinsRing};
pub use types::{
    validate_replay_clock_config, ClockMode, L2QueueConfig, L2QueueTelemetryAtomic,
    L2QueueTelemetrySnapshot, ReplayClockSource, SimulatedExecutionConfig, TradeThroughFillModel,
    TradeThroughPaperConfig,
};
use types::{DEFAULT_EVENT_QUEUE_CAPACITY, DEFAULT_FILL_DELAY_MS, MAX_OPEN_ORDERS};
use virtual_clock::VirtualSimState;
use wall_l2_queue::{
    init_wall_l2_queue, match_wall_l2_trade_print, process_wall_l2_book_update,
    WallL2BookUpdateCtx, WallL2TradeMatch,
};

pub(super) type MarketBinding = Arc<OnceLock<Arc<dyn snapshot::SnapshotReader<MarketView>>>>;
pub(super) type TradeBinding =
    Arc<OnceLock<std::sync::Mutex<Option<broadcast::Receiver<ports::Trade>>>>>;

/// Zero-allocation atomic execution-selectivity telemetry counters for `SimulatedExecutionClient`,
/// unified with `engine::telemetry::SelectivityCountersAtomic`.
pub type SimulatedExecutionTelemetry = engine::telemetry::SelectivityCountersAtomic;

/// Point-in-time snapshot of [`SimulatedExecutionTelemetry`].
pub type SimulatedExecutionTelemetrySnapshot = engine::telemetry::SelectivityCountersSnapshot;

#[derive(Clone)]
struct PendingOrder {
    order: OpenOrder,
    tif: TimeInForce,
    reduce_only: bool,
    ordinal: u64,
    eligible_at: Instant,
    activated: bool,
    cancel_effective_at: Option<Instant>,
    filled_notional: Decimal,
    cum_trade_through_notional_usd: Decimal,
    queue_ahead_usd: Decimal,
    missed_touch_recorded: bool,
    l2_queue: Option<L2OrderQueueState>,
}

struct PaperState {
    wall_clock_origin: Instant,
    orders: HashMap<OrderId, PendingOrder>,
    books: HashMap<Symbol, BookBudget>,
    positions: HashMap<Symbol, Decimal>,
    burst: HashMap<Symbol, SymbolBurstState>,
}

impl Default for PaperState {
    fn default() -> Self {
        Self {
            wall_clock_origin: Instant::now(),
            orders: HashMap::new(),
            books: HashMap::new(),
            positions: HashMap::new(),
            burst: HashMap::new(),
        }
    }
}

impl PaperState {
    fn observe_trade(&mut self, trade: &ports::Trade, instant: Instant, now: Timestamp) {
        let clock_us = instant_to_clock_us(self.wall_clock_origin, instant);
        self.burst
            .entry(trade.symbol.clone())
            .or_default()
            .observe_trade(trade, clock_us, now);
    }

    fn compute_burst_extra_delay_ms(
        &mut self,
        symbol: &Symbol,
        cfg: &TradeThroughPaperConfig,
        instant: Instant,
    ) -> u64 {
        let clock_us = instant_to_clock_us(self.wall_clock_origin, instant);
        self.burst
            .get_mut(symbol)
            .map_or(0, |state| state.compute_burst_extra_delay_ms(cfg, clock_us))
    }
}

pub struct SimulatedExecutionClient {
    venue: VenueId,
    clock_mode: ClockMode,
    events_tx: Sender<ExecutionEvent>,
    events_rx: Arc<Mutex<Option<Receiver<ExecutionEvent>>>>,
    id_counter: Arc<AtomicU64>,
    connected: Arc<AtomicBool>,
    dropped_events: Arc<AtomicU64>,
    state: Arc<Mutex<PaperState>>,
    market: MarketBinding,
    trades: TradeBinding,
    matcher: Option<JoinHandle<()>>,
    fill_delay_ms: u64,
    trade_through: Option<TradeThroughPaperConfig>,
    trade_stream_closed_count: Arc<AtomicU64>,
    telemetry: Arc<SimulatedExecutionTelemetry>,
    l2_telemetry: Arc<L2QueueTelemetryAtomic>,
    virtual_sim: Option<VirtualSimState>,
}

impl SimulatedExecutionClient {
    pub fn new(venue: VenueId) -> Self {
        Self::new_with_event_queue_capacity(venue, DEFAULT_EVENT_QUEUE_CAPACITY)
    }

    pub fn new_with_event_queue_capacity(venue: VenueId, event_queue_capacity: usize) -> Self {
        let (tx, rx) = channel(event_queue_capacity.max(1));
        Self {
            venue,
            clock_mode: ClockMode::WallClock,
            events_tx: tx,
            events_rx: Arc::new(Mutex::new(Some(rx))),
            id_counter: Arc::new(AtomicU64::new(1)),
            connected: Arc::new(AtomicBool::new(false)),
            dropped_events: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(PaperState::default())),
            market: Arc::new(OnceLock::new()),
            trades: Arc::new(OnceLock::new()),
            matcher: None,
            fill_delay_ms: DEFAULT_FILL_DELAY_MS,
            trade_through: None,
            trade_stream_closed_count: Arc::new(AtomicU64::new(0)),
            telemetry: Arc::new(SimulatedExecutionTelemetry::default()),
            l2_telemetry: Arc::new(L2QueueTelemetryAtomic::default()),
            virtual_sim: None,
        }
    }

    /// Construct a lock-step virtual-event-time simulator validated fail-closed
    /// against replay clock causality constraints.
    pub fn try_new_virtual(
        venue: VenueId,
        mut config: SimulatedExecutionConfig,
    ) -> HftResult<Self> {
        config.clock_mode = ClockMode::VirtualEventTime;
        if let Some(tt) = &mut config.trade_through {
            tt.clock_mode = ClockMode::VirtualEventTime;
            tt.replay_clock = config.replay_clock;
            tt.response_latency_ms = config.response_latency_ms;
            tt.fill_delta_vs_md_ms = config.fill_delta_vs_md_ms;
        }
        config.validate()?;
        let mut client = Self::new(venue);
        client.clock_mode = ClockMode::VirtualEventTime;
        client.fill_delay_ms = config.submit_latency_ms;
        client.trade_through = config.trade_through.clone();
        client.connected.store(true, Ordering::Release);
        client.virtual_sim = Some(VirtualSimState::new(
            venue,
            config,
            client.telemetry.clone(),
            client.l2_telemetry.clone(),
        ));
        Ok(client)
    }

    /// Construct a trade-through virtual-event-time simulator with fail-closed validation.
    pub fn try_with_trade_through_virtual(
        venue: VenueId,
        mut config: TradeThroughPaperConfig,
    ) -> HftResult<Self> {
        config.clock_mode = ClockMode::VirtualEventTime;
        Self::try_new_virtual(venue, SimulatedExecutionConfig::from_trade_through(config))
    }

    pub fn with_trade_through_paper(venue: VenueId, config: TradeThroughPaperConfig) -> Self {
        Self::new(venue).with_trade_through_config(config)
    }

    pub fn with_trade_through_config(mut self, mut config: TradeThroughPaperConfig) -> Self {
        config.clock_mode = ClockMode::WallClock;
        self.clock_mode = ClockMode::WallClock;
        self.fill_delay_ms = config.fill_delay_ms;
        self.virtual_sim = None;
        self.trade_through = Some(config);
        self
    }

    /// Share an external `SelectivityCountersAtomic` with `EngineTelemetry` / `SystemRuntime`.
    pub fn with_telemetry(mut self, telemetry: Arc<SimulatedExecutionTelemetry>) -> Self {
        self.telemetry = telemetry;
        if let Some(sim) = &mut self.virtual_sim {
            sim.telemetry = self.telemetry.clone();
        }
        self
    }

    pub const fn clock_mode(&self) -> ClockMode {
        self.clock_mode
    }

    pub fn virtual_config(&self) -> Option<&SimulatedExecutionConfig> {
        self.virtual_sim.as_ref().map(VirtualSimState::config)
    }

    pub fn register_instrument_precision_virtual(
        &mut self,
        symbol: Symbol,
        precision: InstrumentPrecision,
    ) {
        if let Some(sim) = &mut self.virtual_sim {
            sim.register_instrument_precision(symbol, precision);
        }
    }

    pub fn enable_split_public_feed_virtual(&mut self) {
        if let Some(sim) = &mut self.virtual_sim {
            sim.enable_split_public_feed();
        }
    }

    pub fn on_public_market_event_virtual(
        &mut self,
        event: &MarketEvent,
        public_now_us: Timestamp,
    ) -> HftResult<()> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config(
                "on_public_market_event_virtual requires ClockMode::VirtualEventTime".into(),
            )
        })?;
        sim.on_public_market_event_virtual(event, public_now_us)
    }

    pub fn on_market_event_virtual(
        &mut self,
        event: &MarketEvent,
        exchange_now_us: Timestamp,
    ) -> HftResult<()> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config("on_market_event_virtual requires ClockMode::VirtualEventTime".into())
        })?;
        sim.on_market_event_virtual(event, exchange_now_us)
    }

    pub fn advance_virtual_deadlines_up_to(&mut self, exchange_now_us: Timestamp) -> HftResult<()> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config(
                "advance_virtual_deadlines_up_to requires ClockMode::VirtualEventTime".into(),
            )
        })?;
        sim.advance_internal_deadlines_up_to(exchange_now_us, false)
    }

    pub fn place_order_virtual(
        &mut self,
        envelope: &OrderIntentEnvelope,
        submit_ts_us: Timestamp,
    ) -> HftResult<OrderId> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config("place_order_virtual requires ClockMode::VirtualEventTime".into())
        })?;
        sim.place_order_virtual(envelope, submit_ts_us)
    }

    pub fn cancel_order_virtual(
        &mut self,
        order_id: &OrderId,
        cancel_ts_us: Timestamp,
    ) -> HftResult<()> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config("cancel_order_virtual requires ClockMode::VirtualEventTime".into())
        })?;
        sim.cancel_order_virtual(order_id, cancel_ts_us)
    }

    pub fn modify_order_virtual(
        &mut self,
        order_id: &OrderId,
        new_quantity: Option<Quantity>,
        new_price: Option<Price>,
        modify_ts_us: Timestamp,
    ) -> HftResult<OrderId> {
        let sim = self.virtual_sim.as_mut().ok_or_else(|| {
            HftError::Config("modify_order_virtual requires ClockMode::VirtualEventTime".into())
        })?;
        sim.modify_order_virtual(order_id, new_quantity, new_price, modify_ts_us)
    }

    pub fn next_due_event_ts(&self) -> Option<Timestamp> {
        self.virtual_sim
            .as_ref()
            .and_then(VirtualSimState::next_due_event_ts)
    }

    pub fn next_internal_deadline_ts(&self) -> Option<Timestamp> {
        self.virtual_sim
            .as_ref()
            .and_then(VirtualSimState::next_internal_deadline_ts)
    }

    pub fn drain_due_events(&mut self, up_to_ts_us: Timestamp) -> Vec<ExecutionEvent> {
        self.virtual_sim
            .as_mut()
            .map_or_else(Vec::new, |sim| sim.drain_due_events(up_to_ts_us))
    }

    pub fn simulated_position_virtual(&self, symbol: &Symbol) -> Decimal {
        self.virtual_sim
            .as_ref()
            .map_or(Decimal::ZERO, |sim| sim.simulated_position(symbol))
    }

    pub fn open_orders_virtual(&self) -> Vec<OpenOrder> {
        self.virtual_sim
            .as_ref()
            .map_or_else(Vec::new, VirtualSimState::open_orders)
    }

    pub fn bbo_virtual(&self, symbol: &Symbol) -> Option<(Price, Price)> {
        self.virtual_sim
            .as_ref()
            .and_then(|sim| sim.bbo_for(symbol))
    }

    pub fn burst_extra_delay_ms_virtual(&mut self, symbol: &Symbol, now_us: Timestamp) -> u64 {
        self.virtual_sim
            .as_mut()
            .map_or(0, |sim| sim.public_burst_extra_delay_ms(symbol, now_us))
    }

    pub fn trade_through_config(&self) -> Option<&TradeThroughPaperConfig> {
        self.trade_through.as_ref()
    }

    pub fn telemetry(&self) -> Arc<SimulatedExecutionTelemetry> {
        self.telemetry.clone()
    }

    pub fn telemetry_snapshot(&self) -> SimulatedExecutionTelemetrySnapshot {
        self.telemetry.snapshot()
    }

    pub fn l2_queue_telemetry(&self) -> Arc<L2QueueTelemetryAtomic> {
        self.l2_telemetry.clone()
    }

    pub fn l2_queue_telemetry_snapshot(&self) -> L2QueueTelemetrySnapshot {
        self.l2_telemetry.snapshot()
    }

    pub async fn burst_extra_delay_ms_at(&self, symbol: &Symbol, instant: Instant) -> u64 {
        let Some(cfg) = &self.trade_through else {
            return 0;
        };
        let mut state = self.state.lock().await;
        state.compute_burst_extra_delay_ms(symbol, cfg, instant)
    }

    pub(super) fn market_binding(&self) -> MarketBinding {
        self.market.clone()
    }

    pub fn bind_market_reader(
        &self,
        reader: Arc<dyn snapshot::SnapshotReader<MarketView>>,
    ) -> bool {
        self.market.set(reader).is_ok()
    }

    pub(super) fn trade_binding(&self) -> TradeBinding {
        self.trades.clone()
    }

    pub fn bind_trade_receiver(&self, rx: broadcast::Receiver<ports::Trade>) -> bool {
        self.trades.set(std::sync::Mutex::new(Some(rx))).is_ok()
    }

    pub fn trade_stream_closed_count(&self) -> u64 {
        self.trade_stream_closed_count.load(Ordering::Acquire)
    }

    pub fn is_matcher_running(&self) -> bool {
        self.matcher
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    pub async fn simulated_position(&self, symbol: &Symbol) -> Decimal {
        self.state
            .lock()
            .await
            .positions
            .get(symbol)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    pub async fn tick_at(
        &self,
        view: &MarketView,
        instant: Instant,
        now: Timestamp,
    ) -> HftResult<()> {
        let mut state = self.state.lock().await;
        let ctx = MatchOrderContext {
            venue: self.venue,
            sender: &self.events_tx,
            dropped: &self.dropped_events,
            counter: &self.id_counter,
            telemetry: &self.telemetry,
            l2_telemetry: &self.l2_telemetry,
        };
        if let Some(cfg) = &self.trade_through {
            match_trade_through_orders(&mut state, view, &ctx, cfg, instant, now)
        } else {
            match_orders(&mut state, view, &ctx, instant, now)
        }
    }

    pub async fn process_trade_at(
        &self,
        trade: &ports::Trade,
        view: &MarketView,
        instant: Instant,
        now: Timestamp,
    ) -> HftResult<()> {
        let Some(cfg) = &self.trade_through else {
            return Ok(());
        };
        if trade.source_venue.is_some_and(|v| v != self.venue) {
            return Ok(());
        }
        if cfg.fill_model.l2_queue_config().is_some()
            && (trade.price.0 <= Decimal::ZERO || trade.quantity.0 <= Decimal::ZERO)
        {
            return Ok(());
        }
        let mut state = self.state.lock().await;
        state.observe_trade(trade, instant, now);
        let ctx = MatchOrderContext {
            venue: self.venue,
            sender: &self.events_tx,
            dropped: &self.dropped_events,
            counter: &self.id_counter,
            telemetry: &self.telemetry,
            l2_telemetry: &self.l2_telemetry,
        };
        match_trade_through_orders(&mut state, view, &ctx, cfg, instant, now)?;
        match_trade_print(&mut state, trade, view, &ctx, cfg, instant, now)
    }

    fn current_timestamp() -> Timestamp {
        hft_core::now_micros()
    }
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    fn reserve_events(
        &self,
        count: usize,
    ) -> HftResult<tokio::sync::mpsc::PermitIterator<'_, ExecutionEvent>> {
        reserve_events(&self.events_tx, &self.dropped_events, count)
    }

    fn start_matcher(&mut self) {
        if self.clock_mode == ClockMode::VirtualEventTime {
            return;
        }
        if self
            .matcher
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let state = self.state.clone();
        let market = self.market.clone();
        let trades = self.trades.clone();
        let sender = self.events_tx.clone();
        let dropped = self.dropped_events.clone();
        let connected = self.connected.clone();
        let counter = self.id_counter.clone();
        let venue = self.venue;
        let trade_through = self.trade_through.clone();
        let trade_stream_closed_count = self.trade_stream_closed_count.clone();
        let telemetry = self.telemetry.clone();
        let l2_telemetry = self.l2_telemetry.clone();
        self.matcher = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let take_trade_rx = |binding: &TradeBinding| {
                binding
                    .get()
                    .and_then(|slot| slot.lock().ok())
                    .and_then(|mut guard| guard.take())
            };
            let mut trade_rx = take_trade_rx(&trades);
            let mut trade_stream_closed = false;
            loop {
                if sender.is_closed() {
                    break;
                }
                if let Some(cfg) = &trade_through {
                    if trade_rx.is_none() && !trade_stream_closed {
                        trade_rx = take_trade_rx(&trades);
                    }
                    tokio::select! {
                        _ = interval.tick() => {
                            if sender.is_closed() {
                                break;
                            }
                            let Some(reader) = market.get() else {
                                continue;
                            };
                            let view = reader.load();
                            let mut state = state.lock().await;
                            let ctx = MatchOrderContext {
                                venue,
                                sender: &sender,
                                dropped: &dropped,
                                counter: &counter,
                                telemetry: &telemetry,
                                l2_telemetry: &l2_telemetry,
                            };
                            if let Err(error) = match_trade_through_orders(
                                &mut state,
                                &view,
                                &ctx,
                                cfg,
                                Instant::now(),
                                Self::current_timestamp(),
                            ) {
                                connected.store(false, Ordering::Release);
                                tracing::error!(%error, "trade-through paper matcher stopped");
                                break;
                            }
                        }
                        recv = async {
                            match trade_rx.as_mut() {
                                Some(rx) => Some(rx.recv().await),
                                None => std::future::pending::<Option<Result<ports::Trade, broadcast::error::RecvError>>>().await,
                            }
                        } => {
                            let trade = match recv {
                                Some(Ok(trade)) => trade,
                                Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                                    tracing::warn!(
                                        venue = %venue,
                                        skipped,
                                        "trade-through paper matcher lagged on trade broadcast"
                                    );
                                    continue;
                                }
                                Some(Err(broadcast::error::RecvError::Closed)) => {
                                    tracing::info!(
                                        venue = %venue,
                                        "trade-through paper matcher trade broadcast closed; detaching receiver"
                                    );
                                    trade_rx = None;
                                    trade_stream_closed = true;
                                    trade_stream_closed_count.fetch_add(1, Ordering::Release);
                                    continue;
                                }
                                None => continue,
                            };
                            if trade.source_venue.is_some_and(|v| v != venue) {
                                continue;
                            }
                            let Some(reader) = market.get() else {
                                continue;
                            };
                            let view = reader.load();
                            let mut state = state.lock().await;
                            let ctx = MatchOrderContext {
                                venue,
                                sender: &sender,
                                dropped: &dropped,
                                counter: &counter,
                                telemetry: &telemetry,
                                l2_telemetry: &l2_telemetry,
                            };
                            let now_inst = Instant::now();
                            let now_ts = Self::current_timestamp();
                            if cfg.fill_model.l2_queue_config().is_some()
                                && (trade.price.0 <= Decimal::ZERO
                                    || trade.quantity.0 <= Decimal::ZERO)
                            {
                                continue;
                            }
                            state.observe_trade(&trade, now_inst, now_ts);
                            if let Err(error) = match_trade_through_orders(&mut state, &view, &ctx, cfg, now_inst, now_ts)
                                .and_then(|()| match_trade_print(&mut state, &trade, &view, &ctx, cfg, now_inst, now_ts))
                            {
                                connected.store(false, Ordering::Release);
                                tracing::error!(%error, "trade-through paper trade match stopped");
                                break;
                            }
                        }
                    }
                } else {
                    interval.tick().await;
                    if sender.is_closed() {
                        break;
                    }
                    let Some(reader) = market.get() else {
                        continue;
                    };
                    let view = reader.load();
                    let mut state = state.lock().await;
                    if let Err(error) = match_orders(
                        &mut state,
                        &view,
                        &MatchOrderContext {
                            venue,
                            sender: &sender,
                            dropped: &dropped,
                            counter: &counter,
                            telemetry: &telemetry,
                            l2_telemetry: &l2_telemetry,
                        },
                        Instant::now(),
                        Self::current_timestamp(),
                    ) {
                        connected.store(false, Ordering::Release);
                        tracing::error!(%error, "paper matcher stopped before changing unreported order state");
                        break;
                    }
                }
            }
        }));
    }
}

impl Drop for SimulatedExecutionClient {
    fn drop(&mut self) {
        if let Some(task) = self.matcher.take() {
            task.abort();
        }
    }
}

fn reserve_events<'a>(
    sender: &'a Sender<ExecutionEvent>,
    dropped: &AtomicU64,
    count: usize,
) -> HftResult<tokio::sync::mpsc::PermitIterator<'a, ExecutionEvent>> {
    sender.try_reserve_many(count).map_err(|_| {
        dropped.fetch_add(1, Ordering::Relaxed);
        HftError::Execution(
            "simulated execution event queue lacks capacity for atomic update".into(),
        )
    })
}

struct MatchOrderContext<'a> {
    venue: VenueId,
    sender: &'a Sender<ExecutionEvent>,
    dropped: &'a AtomicU64,
    counter: &'a AtomicU64,
    telemetry: &'a SimulatedExecutionTelemetry,
    l2_telemetry: &'a L2QueueTelemetryAtomic,
}

fn match_orders(
    state: &mut PaperState,
    view: &MarketView,
    ctx: &MatchOrderContext<'_>,
    instant: Instant,
    now: u64,
) -> HftResult<()> {
    let venue = ctx.venue;
    let sender = ctx.sender;
    let dropped = ctx.dropped;
    let counter = ctx.counter;
    // Observe every tracked symbol even during the arrival delay or between
    // orders, so disappearance/reappearance is not mistaken for unchanged depth.
    for (symbol, budget) in &mut state.books {
        if let Some(book) = view.get_orderbook(&VenueSymbol::new(venue, symbol.clone())) {
            if book.is_synthetic {
                continue;
            }
            if let Some(snapshot) = displayed_snapshot(book) {
                budget.observe(&snapshot, now);
            } else {
                budget.clear_levels();
            }
        } else {
            budget.clear_levels();
        }
    }
    let mut order_ids: Vec<_> = state
        .orders
        .iter()
        .map(|(id, pending)| (pending.ordinal, id.clone()))
        .collect();
    order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);
    for (_, id) in order_ids {
        let pending = &state.orders[&id];
        if pending.eligible_at > instant {
            continue;
        }
        let symbol = pending.order.symbol.clone();
        let effective_remaining = if pending.reduce_only {
            let allowed = reduce_only_allowed_qty(
                &state.positions,
                &symbol,
                pending.order.side,
                pending.order.remaining_quantity.0,
            );
            if allowed <= Decimal::ZERO {
                let mut permits = reserve_events(sender, dropped, 1)?;
                state.orders.remove(&id);
                permits.next().unwrap().send(ExecutionEvent::OrderReject {
                    order_id: id,
                    reason: "reduce_only order rejected: no opposing simulated position"
                        .to_string(),
                    timestamp: now,
                });
                continue;
            }
            Quantity(allowed)
        } else {
            pending.order.remaining_quantity
        };
        let reduce_only_clamped =
            pending.reduce_only && effective_remaining.0 < pending.order.remaining_quantity.0;
        let mut budget = state.books.get(&symbol).cloned().unwrap_or_default();
        let observed_book = view.get_orderbook(&VenueSymbol::new(venue, symbol.clone()));
        let observed = if observed_book.is_some_and(|book| book.is_synthetic) {
            false
        } else {
            observed_book
                .and_then(displayed_snapshot)
                .is_some_and(|snapshot| budget.observe(&snapshot, now))
        };
        let original_budget = budget.clone();
        let mut fills = if observed
            || (observed_book.is_some_and(|b| b.is_synthetic) && budget.is_fresh(now))
        {
            budget
                .fills(
                    pending.order.side,
                    pending.order.order_type,
                    pending.order.price,
                    effective_remaining,
                )
                .into_iter()
                .map(|fill| (fill.price, fill.quantity))
                .collect()
        } else {
            Vec::new()
        };
        let total: Decimal = fills.iter().map(|(_, quantity)| quantity.0).sum();
        if pending.tif == TimeInForce::FOK && total < pending.order.remaining_quantity.0 {
            fills.clear();
            budget = original_budget;
        }
        let total: Decimal = fills.iter().map(|(_, quantity)| quantity.0).sum();
        let completed = total == pending.order.remaining_quantity.0;
        let canceled = !completed
            && (pending.tif != TimeInForce::GTC
                || pending.order.order_type == OrderType::Market
                || (reduce_only_clamped && total == effective_remaining.0));
        let had_fills = !fills.is_empty();
        let count = fills.len() + usize::from(completed || canceled);
        if count == 0 {
            if observed {
                state.books.insert(symbol, budget);
            }
            continue;
        }
        let permits = reserve_events(sender, dropped, count)?;
        let mut pending = state.orders[&id].clone();
        let mut events = Vec::with_capacity(count);
        for (price, quantity) in fills {
            apply_position_fill(
                &mut state.positions,
                &symbol,
                pending.order.side,
                quantity.0,
            );
            pending.order.filled_quantity.0 += quantity.0;
            pending.order.remaining_quantity.0 -= quantity.0;
            pending.filled_notional = price
                .0
                .checked_mul(quantity.0)
                .and_then(|notional| pending.filled_notional.checked_add(notional))
                .ok_or_else(|| HftError::Execution("paper fill notional overflow".into()))?;
            pending.order.updated_at = now;
            pending.order.status = OrderStatus::PartiallyFilled;
            events.push(ExecutionEvent::Fill {
                order_id: id.clone(),
                price,
                quantity,
                timestamp: now,
                fill_id: format!(
                    "sim_fill_{}_{}",
                    venue.as_str(),
                    counter.fetch_add(1, Ordering::Relaxed)
                ),
            });
        }
        if completed {
            events.push(ExecutionEvent::OrderCompleted {
                order_id: id.clone(),
                final_price: Price(pending.filled_notional / pending.order.filled_quantity.0),
                total_filled: pending.order.filled_quantity,
                timestamp: now,
            });
        } else if canceled {
            events.push(ExecutionEvent::OrderCanceled {
                order_id: id.clone(),
                timestamp: now,
            });
        }
        if observed || had_fills {
            state.books.insert(symbol, budget);
        }
        if completed || canceled {
            state.orders.remove(&id);
        } else {
            state.orders.insert(id, pending);
        }
        for (permit, event) in permits.zip(events) {
            permit.send(event);
        }
    }
    Ok(())
}

fn bbo_prices(view: &MarketView, venue: VenueId, symbol: &Symbol) -> Option<(Price, Price)> {
    let book = view.get_orderbook(&VenueSymbol::new(venue, symbol.clone()))?;
    if book.is_synthetic {
        return None;
    }
    let bid = book.bid_prices.first().copied()?;
    let ask = book.ask_prices.first().copied()?;
    if bid.0 <= Decimal::ZERO || ask.0 <= Decimal::ZERO || bid.0 >= ask.0 {
        return None;
    }
    Some((bid, ask))
}

fn match_trade_through_orders(
    state: &mut PaperState,
    view: &MarketView,
    ctx: &MatchOrderContext<'_>,
    cfg: &TradeThroughPaperConfig,
    instant: Instant,
    now: Timestamp,
) -> HftResult<()> {
    let mut order_ids: Vec<_> = state
        .orders
        .iter()
        .map(|(id, pending)| (pending.ordinal, id.clone()))
        .collect();
    order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);
    let mut exact_lock_claimed: HashMap<(Symbol, bool, Decimal), Decimal> = HashMap::new();

    for (_, id) in order_ids {
        let Some(pending) = state.orders.get(&id).cloned() else {
            continue;
        };

        // Finalize pending cancellations once cancel_delay_ms has elapsed.
        if pending
            .cancel_effective_at
            .is_some_and(|cancel_at| instant >= cancel_at)
        {
            let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
            let touched_unfilled = pending.cum_trade_through_notional_usd > Decimal::ZERO
                || pending
                    .l2_queue
                    .as_ref()
                    .is_some_and(L2OrderQueueState::touched_while_queued);
            if touched_unfilled
                && pending.order.filled_quantity.0 == Decimal::ZERO
                && !pending.missed_touch_recorded
            {
                ctx.telemetry
                    .missed_touch_queue_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            state.orders.remove(&id);
            permits.next().unwrap().send(ExecutionEvent::OrderCanceled {
                order_id: id,
                timestamp: now,
            });
            continue;
        }

        // Order is still in placement latency flight.
        if pending.eligible_at > instant {
            continue;
        }
        if pending.activated {
            if let Some(l2_cfg) = cfg.fill_model.l2_queue_config() {
                let book_ctx = WallL2BookUpdateCtx {
                    view,
                    ctx,
                    tt_cfg: cfg,
                    l2_cfg,
                    now,
                };
                process_wall_l2_book_update(state, &book_ctx, &id, &mut exact_lock_claimed)?;
            }
            continue;
        }

        let bbo = bbo_prices(view, ctx.venue, &pending.order.symbol);

        match (pending.order.order_type, pending.tif) {
            (OrderType::Limit, TimeInForce::PostOnly) => {
                let Some(limit_px) = pending.order.price else {
                    let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                    state.orders.remove(&id);
                    permits.next().unwrap().send(ExecutionEvent::OrderReject {
                        order_id: id,
                        reason: "PostOnly order missing limit price".to_string(),
                        timestamp: now,
                    });
                    continue;
                };
                let crosses_bbo = cfg.post_only_reject_on_cross
                    && bbo.is_some_and(|(bid1, ask1)| match pending.order.side {
                        hft_core::Side::Buy => limit_px.0 >= ask1.0,
                        hft_core::Side::Sell => limit_px.0 <= bid1.0,
                    });
                if crosses_bbo {
                    let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                    state.orders.remove(&id);
                    ctx.telemetry
                        .post_only_reject_count
                        .fetch_add(1, Ordering::Relaxed);
                    permits.next().unwrap().send(ExecutionEvent::OrderReject {
                        order_id: id,
                        reason: "PostOnly order would cross BBO and take liquidity".to_string(),
                        timestamp: now,
                    });
                } else {
                    let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                    let initial_l2 = cfg.fill_model.l2_queue_config().map(|l2_cfg| {
                        init_wall_l2_queue(
                            view,
                            ctx.venue,
                            &pending.order.symbol,
                            pending.order.side,
                            limit_px,
                            l2_cfg,
                            ctx.l2_telemetry,
                        )
                    });
                    if let Some(entry) = state.orders.get_mut(&id) {
                        entry.activated = true;
                        entry.order.status = OrderStatus::Accepted;
                        entry.order.updated_at = now;
                        entry.l2_queue = initial_l2;
                    }
                    permits.next().unwrap().send(ExecutionEvent::OrderAck {
                        order_id: id,
                        timestamp: now,
                    });
                }
            }
            (OrderType::Limit, TimeInForce::IOC) | (OrderType::Market, _) => {
                let fill_px = bbo.and_then(|(bid1, ask1)| match pending.order.side {
                    hft_core::Side::Buy => {
                        let marketable = pending.order.order_type == OrderType::Market
                            || pending.order.price.is_some_and(|p| p.0 >= ask1.0);
                        marketable.then_some(ask1)
                    }
                    hft_core::Side::Sell => {
                        let marketable = pending.order.order_type == OrderType::Market
                            || pending.order.price.is_some_and(|p| p.0 <= bid1.0);
                        marketable.then_some(bid1)
                    }
                });
                if let Some(exec_px) = fill_px {
                    let requested_qty = pending.order.remaining_quantity;
                    let (qty, clamped) = if pending.reduce_only {
                        let allowed = reduce_only_allowed_qty(
                            &state.positions,
                            &pending.order.symbol,
                            pending.order.side,
                            requested_qty.0,
                        );
                        if allowed <= Decimal::ZERO {
                            let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                            state.orders.remove(&id);
                            permits.next().unwrap().send(ExecutionEvent::OrderReject {
                                order_id: id,
                                reason:
                                    "reduce_only IOC order rejected: no opposing simulated position"
                                        .to_string(),
                                timestamp: now,
                            });
                            continue;
                        }
                        (Quantity(allowed), allowed < requested_qty.0)
                    } else {
                        (requested_qty, false)
                    };
                    let notional = exec_px.0 * qty.0;
                    let fee = compute_fee_usd(notional, cfg.taker_fee_bps);
                    let fill_id = format!(
                        "sim_fill_{}_{}",
                        ctx.venue.as_str(),
                        ctx.counter.fetch_add(1, Ordering::Relaxed)
                    );
                    let event_count = 2 + usize::from(fee > Decimal::ZERO);
                    let permits = reserve_events(ctx.sender, ctx.dropped, event_count)?;
                    let mut events = Vec::with_capacity(event_count);
                    events.push(ExecutionEvent::Fill {
                        order_id: id.clone(),
                        price: exec_px,
                        quantity: qty,
                        timestamp: now,
                        fill_id: fill_id.clone(),
                    });
                    if fee > Decimal::ZERO {
                        events.push(ExecutionEvent::FeeCharged {
                            order_id: id.clone(),
                            amount: fee,
                            timestamp: now,
                            fill_id,
                        });
                    }
                    if clamped {
                        events.push(ExecutionEvent::OrderCanceled {
                            order_id: id.clone(),
                            timestamp: now,
                        });
                    } else {
                        events.push(ExecutionEvent::OrderCompleted {
                            order_id: id.clone(),
                            final_price: exec_px,
                            total_filled: qty,
                            timestamp: now,
                        });
                    }
                    apply_position_fill(
                        &mut state.positions,
                        &pending.order.symbol,
                        pending.order.side,
                        qty.0,
                    );
                    state.orders.remove(&id);
                    for (permit, event) in permits.zip(events) {
                        permit.send(event);
                    }
                } else {
                    let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                    state.orders.remove(&id);
                    permits.next().unwrap().send(ExecutionEvent::OrderCanceled {
                        order_id: id,
                        timestamp: now,
                    });
                }
            }
            _ => {
                let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                let initial_l2 = cfg.fill_model.l2_queue_config().and_then(|l2_cfg| {
                    let limit_px = pending.order.price?;
                    Some(init_wall_l2_queue(
                        view,
                        ctx.venue,
                        &pending.order.symbol,
                        pending.order.side,
                        limit_px,
                        l2_cfg,
                        ctx.l2_telemetry,
                    ))
                });
                if let Some(entry) = state.orders.get_mut(&id) {
                    entry.activated = true;
                    entry.order.status = OrderStatus::Accepted;
                    entry.order.updated_at = now;
                    entry.l2_queue = initial_l2;
                }
                permits.next().unwrap().send(ExecutionEvent::OrderAck {
                    order_id: id.clone(),
                    timestamp: now,
                });
                if let Some(l2_cfg) = cfg.fill_model.l2_queue_config() {
                    if l2_cfg.enable_passive_book_cross && pending.tif == TimeInForce::GTC {
                        let book_ctx = WallL2BookUpdateCtx {
                            view,
                            ctx,
                            tt_cfg: cfg,
                            l2_cfg,
                            now,
                        };
                        process_wall_l2_book_update(
                            state,
                            &book_ctx,
                            &id,
                            &mut exact_lock_claimed,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn compute_partial_fill_delta(
    pending: &PendingOrder,
    cfg: &TradeThroughPaperConfig,
    limit_px: Price,
    cum_trade_through_notional_usd: Decimal,
) -> Decimal {
    compute_partial_fill_delta_from_input(
        &PartialFillInput {
            symbol: &pending.order.symbol,
            original_qty: pending.order.original_quantity.0,
            filled_qty: pending.order.filled_quantity.0,
            remaining_qty: pending.order.remaining_quantity.0,
            queue_ahead_usd: pending.queue_ahead_usd,
            limit_px,
            cum_trade_through_notional_usd,
        },
        cfg,
    )
}

fn match_trade_print(
    state: &mut PaperState,
    trade: &ports::Trade,
    view: &MarketView,
    ctx: &MatchOrderContext<'_>,
    cfg: &TradeThroughPaperConfig,
    instant: Instant,
    now: Timestamp,
) -> HftResult<()> {
    if let Some(l2_cfg) = cfg.fill_model.l2_queue_config() {
        return match_wall_l2_trade_print(
            state,
            &WallL2TradeMatch {
                trade,
                view,
                ctx,
                tt_cfg: cfg,
                l2_cfg,
                instant,
                now,
            },
        );
    }
    let mut order_ids: Vec<_> = state
        .orders
        .iter()
        .filter(|(_, pending)| {
            pending.activated
                && pending.order.symbol == trade.symbol
                && matches!(pending.tif, TimeInForce::PostOnly | TimeInForce::GTC)
                && pending.order.order_type == OrderType::Limit
                && pending
                    .cancel_effective_at
                    .is_none_or(|cancel_at| instant < cancel_at)
        })
        .map(|(id, pending)| (pending.ordinal, id.clone()))
        .collect();
    order_ids.sort_unstable_by_key(|(ordinal, _)| *ordinal);

    let trade_notional_usd = (trade.price.0 * trade.quantity.0).max(Decimal::ZERO);

    for (_, id) in order_ids {
        let Some(pending) = state.orders.get(&id).cloned() else {
            continue;
        };
        let Some(limit_px) = pending.order.price else {
            continue;
        };
        let traded_through = match (pending.order.side, cfg.strict_trade_through) {
            (hft_core::Side::Buy, true) => trade.price.0 < limit_px.0,
            (hft_core::Side::Buy, false) => trade.price.0 <= limit_px.0,
            (hft_core::Side::Sell, true) => trade.price.0 > limit_px.0,
            (hft_core::Side::Sell, false) => trade.price.0 >= limit_px.0,
        };
        if !traded_through {
            continue;
        }

        let cum_trade_through_notional_usd =
            pending.cum_trade_through_notional_usd + trade_notional_usd;
        let desired_qty =
            compute_partial_fill_delta(&pending, cfg, limit_px, cum_trade_through_notional_usd);
        if desired_qty <= Decimal::ZERO {
            if let Some(entry) = state.orders.get_mut(&id) {
                entry.cum_trade_through_notional_usd = cum_trade_through_notional_usd;
            }
            continue;
        }

        let (qty, clamped) = if pending.reduce_only {
            let allowed = reduce_only_allowed_qty(
                &state.positions,
                &pending.order.symbol,
                pending.order.side,
                desired_qty,
            );
            if allowed <= Decimal::ZERO {
                let mut permits = reserve_events(ctx.sender, ctx.dropped, 1)?;
                state.orders.remove(&id);
                permits.next().unwrap().send(ExecutionEvent::OrderReject {
                    order_id: id,
                    reason: "reduce_only resting order rejected: no opposing simulated position"
                        .to_string(),
                    timestamp: now,
                });
                continue;
            }
            (Quantity(allowed), allowed < desired_qty)
        } else {
            (Quantity(desired_qty), false)
        };

        let new_filled_qty = (pending.order.filled_quantity.0 + qty.0).normalize();
        let new_remaining_qty = (pending.order.remaining_quantity.0 - qty.0)
            .max(Decimal::ZERO)
            .normalize();
        let completed = !clamped && new_remaining_qty <= Decimal::ZERO;
        let is_partial = !completed && !clamped;

        let notional = limit_px.0 * qty.0;
        let new_filled_notional = pending.filled_notional + notional;
        let fee = compute_fee_usd(notional, cfg.maker_fee_bps);
        let fill_id = format!(
            "sim_fill_{}_{}",
            ctx.venue.as_str(),
            ctx.counter.fetch_add(1, Ordering::Relaxed)
        );
        let has_terminal = completed || clamped;
        let event_count = 1 + usize::from(fee > Decimal::ZERO) + usize::from(has_terminal);
        let permits = reserve_events(ctx.sender, ctx.dropped, event_count)?;
        let mut events = Vec::with_capacity(event_count);
        events.push(ExecutionEvent::Fill {
            order_id: id.clone(),
            price: limit_px,
            quantity: qty,
            timestamp: now,
            fill_id: fill_id.clone(),
        });
        if fee > Decimal::ZERO {
            events.push(ExecutionEvent::FeeCharged {
                order_id: id.clone(),
                amount: fee,
                timestamp: now,
                fill_id,
            });
        }
        if clamped {
            events.push(ExecutionEvent::OrderCanceled {
                order_id: id.clone(),
                timestamp: now,
            });
        } else if completed {
            let final_price = Price(new_filled_notional / new_filled_qty);
            events.push(ExecutionEvent::OrderCompleted {
                order_id: id.clone(),
                final_price,
                total_filled: Quantity(new_filled_qty),
                timestamp: now,
            });
        }
        apply_position_fill(
            &mut state.positions,
            &pending.order.symbol,
            pending.order.side,
            qty.0,
        );
        if pending.cancel_effective_at.is_some() {
            ctx.telemetry
                .cancel_race_fill_count
                .fetch_add(1, Ordering::Relaxed);
        }
        if is_partial {
            ctx.telemetry
                .partial_fill_count
                .fetch_add(1, Ordering::Relaxed);
            if let Some(entry) = state.orders.get_mut(&id) {
                entry.order.filled_quantity = Quantity(new_filled_qty);
                entry.order.remaining_quantity = Quantity(new_remaining_qty);
                entry.order.status = OrderStatus::PartiallyFilled;
                entry.order.updated_at = now;
                entry.filled_notional = new_filled_notional;
                entry.cum_trade_through_notional_usd = cum_trade_through_notional_usd;
            }
        } else {
            state.orders.remove(&id);
        }
        for (permit, event) in permits.zip(events) {
            permit.send(event);
        }
    }
    Ok(())
}

impl SimulatedExecutionClient {
    async fn place_order_inner(
        &mut self,
        intent: OrderIntent,
        client_order_id: Option<String>,
        reduce_only: bool,
    ) -> HftResult<OrderId> {
        if !self.connected.load(Ordering::Acquire) || self.dropped_events() != 0 {
            return Err(HftError::Execution(
                "paper event delivery is unhealthy".into(),
            ));
        }
        if intent.target_venue != Some(self.venue)
            || intent.quantity.0 <= Decimal::ZERO
            || (intent.order_type == OrderType::Limit
                && intent.price.is_none_or(|price| price.0 <= Decimal::ZERO))
        {
            return Err(HftError::InvalidOrder(
                "paper order needs matching venue, positive quantity and a valid limit price"
                    .into(),
            ));
        }
        let caps = ports::VenueExecutionCapabilities::for_venue(self.venue);
        if !caps.supports_tif(intent.time_in_force) {
            return Err(HftError::InvalidOrder(format!(
                "venue {} does not support time_in_force {:?}",
                self.venue, intent.time_in_force
            )));
        }
        if let Some(cid) = client_order_id.as_deref() {
            if let Err(reason) = caps.validate_client_order_id_len(cid) {
                return Err(HftError::InvalidOrder(reason));
            }
        }
        let now = Self::current_timestamp();
        let view = self
            .market
            .get()
            .ok_or_else(|| {
                HftError::Execution("paper execution requires the canonical market reader".into())
            })?
            .load();
        let book = view
            .get_orderbook(&VenueSymbol::new(self.venue, intent.symbol.clone()))
            .filter(|book| !book.is_synthetic && valid_book(book, now))
            .ok_or_else(|| {
                HftError::Execution("paper execution requires a fresh valid observed book".into())
            })?;
        let arrival_price = Some(match intent.side {
            hft_core::Side::Buy => book.ask_prices[0],
            hft_core::Side::Sell => book.bid_prices[0],
        });
        let ordinal = self.id_counter.fetch_add(1, Ordering::Relaxed);
        let id = OrderId(format!("sim_{}_{}", self.venue.as_str(), ordinal));
        let trade_through_mode = self.trade_through.is_some();
        {
            let mut state = self.state.lock().await;
            if reduce_only {
                let current_pos = state
                    .positions
                    .get(&intent.symbol)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
                let allowed = reduce_only_allowed_qty(
                    &state.positions,
                    &intent.symbol,
                    intent.side,
                    intent.quantity.0,
                );
                if allowed <= Decimal::ZERO {
                    return Err(HftError::InvalidOrder(format!(
                        "reduce_only order rejected for {}: live simulated position is {}",
                        intent.symbol.as_str(),
                        current_pos
                    )));
                }
                if intent.quantity.0 > current_pos.abs() {
                    return Err(HftError::InvalidOrder(format!(
                        "reduce_only order qty {} exceeds simulated position {} for {}",
                        intent.quantity.0,
                        current_pos.abs(),
                        intent.symbol.as_str()
                    )));
                }
            }
            if state.orders.len() >= MAX_OPEN_ORDERS
                || (!state.books.contains_key(&intent.symbol)
                    && state.books.len() >= MAX_OPEN_ORDERS)
            {
                return Err(HftError::Execution(
                    "paper order or tracked-book bound reached".into(),
                ));
            }
            let event_count = if trade_through_mode { 1 } else { 2 };
            let permits = self.reserve_events(event_count)?;
            let mut events = Vec::with_capacity(event_count);
            events.push(ExecutionEvent::OrderNew {
                order_id: id.clone(),
                client_order_id: client_order_id.clone(),
                account_id: None,
                symbol: intent.symbol.clone(),
                side: intent.side,
                quantity: intent.quantity,
                requested_price: intent.price,
                arrival_price,
                timestamp: now,
                venue: Some(self.venue),
                strategy_id: intent.strategy_id,
            });
            if !trade_through_mode {
                events.push(ExecutionEvent::OrderAck {
                    order_id: id.clone(),
                    timestamp: now,
                });
            }
            let now_inst = Instant::now();
            let extra_burst_ms = self.trade_through.as_ref().map_or(0, |cfg| {
                state.compute_burst_extra_delay_ms(&intent.symbol, cfg, now_inst)
            });
            if extra_burst_ms > 0 {
                self.telemetry
                    .burst_latency_applied_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            let total_fill_delay_ms = self.fill_delay_ms.saturating_add(extra_burst_ms);
            let queue_ahead_usd = self.trade_through.as_ref().map_or(Decimal::ZERO, |cfg| {
                if reduce_only {
                    cfg.tp_queue_ahead_usd
                        .unwrap_or_else(|| cfg.fill_model.default_queue_ahead_usd())
                        .max(Decimal::ZERO)
                } else {
                    cfg.fill_model.default_queue_ahead_usd()
                }
            });
            state.books.entry(intent.symbol.clone()).or_default();
            state.orders.insert(
                id.clone(),
                PendingOrder {
                    order: OpenOrder {
                        order_id: id.clone(),
                        client_order_id,
                        symbol: intent.symbol,
                        side: intent.side,
                        order_type: intent.order_type,
                        original_quantity: intent.quantity,
                        remaining_quantity: intent.quantity,
                        filled_quantity: Quantity(Decimal::ZERO),
                        price: intent.price,
                        status: if trade_through_mode {
                            OrderStatus::New
                        } else {
                            OrderStatus::Accepted
                        },
                        created_at: now,
                        updated_at: now,
                    },
                    tif: intent.time_in_force,
                    reduce_only,
                    ordinal,
                    eligible_at: now_inst + Duration::from_millis(total_fill_delay_ms),
                    activated: !trade_through_mode,
                    cancel_effective_at: None,
                    filled_notional: Decimal::ZERO,
                    cum_trade_through_notional_usd: Decimal::ZERO,
                    queue_ahead_usd,
                    missed_touch_recorded: false,
                    l2_queue: None,
                },
            );
            for (permit, event) in permits.zip(events) {
                permit.send(event);
            }
        }
        self.start_matcher();
        Ok(id)
    }
}

#[async_trait]
impl ExecutionClient for SimulatedExecutionClient {
    fn execution_capabilities(&self) -> ports::VenueExecutionCapabilities {
        ports::VenueExecutionCapabilities::for_venue(self.venue)
    }

    async fn place_order(&mut self, intent: OrderIntent) -> HftResult<OrderId> {
        self.place_order_inner(intent, None, false).await
    }

    async fn place_order_envelope(
        &mut self,
        envelope: &ports::OrderIntentEnvelope,
    ) -> HftResult<OrderId> {
        envelope
            .validate_cex_pre_execution(Self::current_timestamp(), None)
            .map_err(|reason| {
                HftError::Execution(format!("execution envelope rejected: {reason:?}"))
            })?;
        self.place_order_inner(
            envelope.intent.clone(),
            (!envelope.client_order_id.is_empty()).then(|| envelope.client_order_id.clone()),
            envelope.lifecycle.reduce_only,
        )
        .await
    }

    async fn cancel_order(&mut self, id: &OrderId) -> HftResult<()> {
        let mut state = self.state.lock().await;
        if let Some(cfg) = &self.trade_through {
            let symbol = state
                .orders
                .get(id)
                .map(|pending| pending.order.symbol.clone())
                .ok_or_else(|| HftError::OrderNotFound(id.0.clone()))?;
            let now_inst = Instant::now();
            let extra_burst_ms = state.compute_burst_extra_delay_ms(&symbol, cfg, now_inst);
            if extra_burst_ms > 0 {
                self.telemetry
                    .burst_latency_applied_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            let total_cancel_delay_ms = cfg.cancel_delay_ms.saturating_add(extra_burst_ms);
            if total_cancel_delay_ms > 0 {
                let pending = state
                    .orders
                    .get_mut(id)
                    .ok_or_else(|| HftError::OrderNotFound(id.0.clone()))?;
                let effective = now_inst + Duration::from_millis(total_cancel_delay_ms);
                pending.cancel_effective_at = Some(
                    pending
                        .cancel_effective_at
                        .map_or(effective, |prev| prev.min(effective)),
                );
                return Ok(());
            }
        } else if !state.orders.contains_key(id) {
            return Err(HftError::OrderNotFound(id.0.clone()));
        }
        let mut permits = self.reserve_events(1)?;
        if let Some(removed) = state.orders.remove(id) {
            let touched_unfilled = removed.cum_trade_through_notional_usd > Decimal::ZERO
                || removed
                    .l2_queue
                    .as_ref()
                    .is_some_and(L2OrderQueueState::touched_while_queued);
            if touched_unfilled
                && removed.order.filled_quantity.0 == Decimal::ZERO
                && !removed.missed_touch_recorded
            {
                self.telemetry
                    .missed_touch_queue_count
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        permits.next().unwrap().send(ExecutionEvent::OrderCanceled {
            order_id: id.clone(),
            timestamp: Self::current_timestamp(),
        });
        Ok(())
    }

    async fn modify_order(
        &mut self,
        id: &OrderId,
        quantity: Option<Quantity>,
        price: Option<Price>,
    ) -> HftResult<OrderId> {
        let caps = ports::VenueExecutionCapabilities::for_venue(self.venue);
        if !caps.supports_native_modify {
            return Err(HftError::InvalidOrder(format!(
                "venue {} does not support native order modify",
                self.venue
            )));
        }
        let mut state = self.state.lock().await;
        let symbol = state
            .orders
            .get(id)
            .map(|pending| pending.order.symbol.clone())
            .ok_or_else(|| HftError::OrderNotFound(id.0.clone()))?;
        let now_inst = Instant::now();
        let extra_burst_ms = self.trade_through.as_ref().map_or(0, |cfg| {
            state.compute_burst_extra_delay_ms(&symbol, cfg, now_inst)
        });
        let pending = state
            .orders
            .get_mut(id)
            .ok_or_else(|| HftError::OrderNotFound(id.0.clone()))?;
        if quantity.is_some_and(|quantity| quantity.0 <= pending.order.filled_quantity.0)
            || price.is_some_and(|price| price.0 <= Decimal::ZERO)
        {
            return Err(HftError::InvalidOrder(
                "paper amendment needs quantity above filled total and positive price".into(),
            ));
        }
        let mut permits = self.reserve_events(1)?;
        if extra_burst_ms > 0 {
            self.telemetry
                .burst_latency_applied_count
                .fetch_add(1, Ordering::Relaxed);
        }
        let old_qty = pending.order.original_quantity;
        let old_px = pending.order.price;
        if let Some(quantity) = quantity {
            pending.order.original_quantity = quantity;
            pending.order.remaining_quantity.0 = quantity.0 - pending.order.filled_quantity.0;
        }
        if let Some(price) = price {
            pending.order.price = Some(price);
        }
        if pending.activated
            && (price.is_some_and(|p| Some(p) != old_px)
                || quantity.is_some_and(|q| q.0 > old_qty.0))
        {
            if let (Some(l2_cfg), Some(px)) = (
                self.trade_through
                    .as_ref()
                    .and_then(|cfg| cfg.fill_model.l2_queue_config()),
                pending.order.price,
            ) {
                pending.l2_queue = self.market.get().map(|reader| {
                    let view = reader.load();
                    init_wall_l2_queue(
                        &view,
                        self.venue,
                        &pending.order.symbol,
                        pending.order.side,
                        px,
                        l2_cfg,
                        &self.l2_telemetry,
                    )
                });
            }
        }
        pending.order.updated_at = Self::current_timestamp();
        pending.eligible_at =
            now_inst + Duration::from_millis(self.fill_delay_ms.saturating_add(extra_burst_ms));
        pending.ordinal = self.id_counter.fetch_add(1, Ordering::Relaxed);
        permits.next().unwrap().send(ExecutionEvent::OrderModified {
            order_id: id.clone(),
            new_quantity: quantity,
            new_price: price,
            timestamp: pending.order.updated_at,
        });
        Ok(id.clone())
    }

    async fn execution_stream(&self) -> HftResult<BoxStream<ExecutionEvent>> {
        let rx = self
            .events_rx
            .lock()
            .await
            .take()
            .ok_or_else(|| HftError::new("Simulated execution stream already taken"))?;
        Ok(Box::pin(ReceiverStream::new(rx).map(Ok)))
    }
    fn is_simulated_execution(&self) -> bool {
        true
    }
    async fn list_open_orders(&self) -> HftResult<Vec<OpenOrder>> {
        Ok(self
            .state
            .lock()
            .await
            .orders
            .values()
            .map(|pending| pending.order.clone())
            .collect())
    }
    async fn connect(&mut self) -> HftResult<()> {
        if self.dropped_events() != 0 {
            return Err(HftError::Execution(
                "paper event delivery is unhealthy".into(),
            ));
        }
        self.connected.store(true, Ordering::Release);
        self.start_matcher();
        Ok(())
    }
    async fn disconnect(&mut self) -> HftResult<()> {
        self.connected.store(false, Ordering::Release);
        if let Some(task) = self.matcher.take() {
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }
    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: self.connected.load(Ordering::Acquire) && self.dropped_events() == 0,
            latency_ms: Some(self.fill_delay_ms as f64),
            last_heartbeat: Self::current_timestamp(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{OrderType, Side, Symbol, TimeInForce};

    fn book_view(ask_quantity: i64, sequence: u64, received_at: u64) -> MarketView {
        let symbol = Symbol::new("BTCUSDT");
        let mut book = engine::aggregation::TopNSnapshot::new(symbol.clone(), 5);
        book.sequence = sequence;
        book.generation = 1;
        book.local_receive = Some(hft_core::LocalReceiveTimestamp::new(received_at));
        book.bid_prices.push(Price(Decimal::from(99)));
        book.bid_quantities.push(Quantity(Decimal::from(10)));
        book.ask_prices.push(Price(Decimal::from(101)));
        book.ask_quantities
            .push(Quantity(Decimal::from(ask_quantity)));
        book.ask_prices.push(Price(Decimal::from(102)));
        book.ask_quantities.push(Quantity(Decimal::from(2)));
        MarketView {
            orderbooks: [(VenueSymbol::new(VenueId::MOCK, symbol), Arc::new(book))]
                .into_iter()
                .collect(),
            arbitrage_opportunities: vec![],
            timestamp: received_at,
            version: sequence,
        }
    }

    fn bind_book(client: &SimulatedExecutionClient) -> Arc<snapshot::ArcSwapPublisher<MarketView>> {
        let publisher = Arc::new(snapshot::ArcSwapPublisher::new(book_view(
            2,
            1,
            hft_core::now_micros(),
        )));
        assert!(client.market_binding().set(publisher.clone()).is_ok());
        client.connected.store(true, Ordering::Release);
        publisher
    }

    async fn tick(client: &SimulatedExecutionClient, view: &MarketView) -> HftResult<()> {
        match_orders(
            &mut *client.state.lock().await,
            view,
            &MatchOrderContext {
                venue: client.venue,
                sender: &client.events_tx,
                dropped: &client.dropped_events,
                counter: &client.id_counter,
                telemetry: &client.telemetry,
                l2_telemetry: &client.l2_telemetry,
            },
            Instant::now() + Duration::from_secs(60),
            hft_core::now_micros(),
        )
    }

    async fn events(client: &SimulatedExecutionClient) -> Vec<ExecutionEvent> {
        let mut received = vec![];
        let mut guard = client.events_rx.lock().await;
        let receiver = guard.as_mut().unwrap();
        while let Ok(event) = receiver.try_recv() {
            received.push(event);
        }
        received
    }

    fn test_intent() -> OrderIntent {
        OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity::from_f64(1.0).expect("valid quantity"),
            order_type: OrderType::Market,
            price: Some(Price::from_f64(50_000.0).expect("valid price")),
            time_in_force: TimeInForce::IOC,
            strategy_id: "sim-test".to_string(),
            target_venue: Some(VenueId::MOCK),
        }
    }

    #[tokio::test]
    async fn simulated_market_order_requires_observed_book() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.connected.store(true, Ordering::Release);
        assert!(
            client.place_order(test_intent()).await.is_err(),
            "a market order cannot fill without an observed execution price"
        );
        assert!(client.list_open_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn simulated_market_order_rejects_a_malformed_displayed_book() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        let mut malformed = book_view(2, 1, hft_core::now_micros());
        let book = Arc::make_mut(malformed.orderbooks.values_mut().next().unwrap());
        book.bid_quantities.pop();
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(malformed)))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        assert!(client.place_order(test_intent()).await.is_err());
        assert!(client.list_open_orders().await.unwrap().is_empty());
    }

    #[test]
    fn simulated_execution_is_marked_non_external() {
        let client = SimulatedExecutionClient::new(VenueId::MOCK);

        assert!(client.is_simulated_execution());
    }

    #[tokio::test]
    async fn simulated_execution_event_queue_is_bounded() {
        let mut client = SimulatedExecutionClient::new_with_event_queue_capacity(VenueId::MOCK, 1);
        bind_book(&client);

        let result = client.place_order(test_intent()).await;

        assert!(result.is_err());
        assert_eq!(client.dropped_events(), 1);
        assert!(client.list_open_orders().await.unwrap().is_empty());
        assert!(events(&client).await.is_empty());
    }

    #[tokio::test]
    async fn simulated_open_orders_are_authoritative_and_cancelable() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);

        let order_id = client
            .place_order(test_intent())
            .await
            .expect("place order");
        let open_orders = client.list_open_orders().await.expect("open orders");
        assert_eq!(open_orders.len(), 1);
        assert_eq!(open_orders[0].order_id, order_id);

        client.cancel_order(&order_id).await.expect("cancel order");
        assert!(client
            .list_open_orders()
            .await
            .expect("open orders after cancel")
            .is_empty());
    }
    #[tokio::test]
    async fn market_fills_use_visible_levels_and_ioc_cancels_unfilled_quantity() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.quantity = Quantity(Decimal::from(5));
        intent.price = Some(Price(Decimal::from(100)));
        client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 1, hft_core::now_micros()))
            .await
            .unwrap();
        let received = events(&client).await;
        let fills: Vec<_> = received
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Fill {
                    price, quantity, ..
                } => Some((price.0, quantity.0)),
                _ => None,
            })
            .collect();
        assert_eq!(
            fills,
            vec![
                (Decimal::from(101), Decimal::from(2)),
                (Decimal::from(102), Decimal::from(2))
            ]
        );
        assert!(matches!(
            received.last(),
            Some(ExecutionEvent::OrderCanceled { .. })
        ));
        assert!(client.list_open_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn malformed_displayed_book_does_not_fill_an_existing_paper_order() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(1));
        let order_id = client.place_order(intent).await.unwrap();
        events(&client).await;

        let mut malformed = book_view(2, 2, hft_core::now_micros());
        let book = Arc::make_mut(malformed.orderbooks.values_mut().next().unwrap());
        book.ask_quantities.pop();
        tick(&client, &malformed).await.unwrap();

        assert!(events(&client).await.is_empty());
        let open_orders = client.list_open_orders().await.unwrap();
        assert_eq!(open_orders.len(), 1);
        assert_eq!(open_orders[0].order_id, order_id);
        assert_eq!(open_orders[0].filled_quantity.0, Decimal::ZERO);
    }

    #[tokio::test]
    async fn limit_partial_fills_share_depth_and_unchanged_quotes_never_replenish_it() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(3));
        let first = client.place_order(intent.clone()).await.unwrap();
        let second = client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 1, hft_core::now_micros()))
            .await
            .unwrap();
        let state = client.list_open_orders().await.unwrap();
        assert_eq!(
            state
                .iter()
                .find(|order| order.order_id == first)
                .unwrap()
                .filled_quantity
                .0,
            Decimal::from(2)
        );
        assert_eq!(
            state
                .iter()
                .find(|order| order.order_id == second)
                .unwrap()
                .filled_quantity
                .0,
            Decimal::ZERO
        );
        events(&client).await;
        tick(&client, &book_view(2, 2, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());
        tick(&client, &book_view(4, 3, hft_core::now_micros()))
            .await
            .unwrap();
        let state = client.list_open_orders().await.unwrap();
        assert_eq!(state.len(), 1);
        assert_eq!(state[0].order_id, second);
        assert_eq!(state[0].filled_quantity.0, Decimal::ONE);
        client
            .modify_order(&second, Some(Quantity(Decimal::from(2))), None)
            .await
            .unwrap();
        let state = client.list_open_orders().await.unwrap();
        assert_eq!(
            state[0].remaining_quantity.0,
            Decimal::ONE,
            "amend quantity is total, not remaining"
        );
        client.cancel_order(&second).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(20, 4, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(
            events(&client).await.is_empty(),
            "canceled orders cannot fill later"
        );
    }

    #[tokio::test]
    async fn non_marketable_limit_waits_and_fok_does_not_consume_partial_depth() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(100)));
        let waiting = client.place_order(intent.clone()).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 1, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(3));
        intent.time_in_force = TimeInForce::FOK;
        client.place_order(intent.clone()).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 2, hft_core::now_micros()))
            .await
            .unwrap();
        let received = events(&client).await;
        assert_eq!(received.len(), 1);
        assert!(matches!(received[0], ExecutionEvent::OrderCanceled { .. }));
        intent.quantity = Quantity(Decimal::from(2));
        client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 3, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(events(&client)
            .await
            .iter()
            .any(|event| matches!(event, ExecutionEvent::OrderCompleted { .. })));
        assert_eq!(
            client.list_open_orders().await.unwrap()[0].order_id,
            waiting
        );
    }

    #[tokio::test]
    async fn simulated_review_new_generation_can_restart_its_sequence() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(2));
        client.place_order(intent.clone()).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 100, hft_core::now_micros()))
            .await
            .unwrap();
        events(&client).await;
        client.place_order(intent).await.unwrap();
        events(&client).await;
        let mut reconnected = book_view(2, 1, hft_core::now_micros());
        Arc::make_mut(reconnected.orderbooks.values_mut().next().unwrap()).generation = 2;
        tick(&client, &reconnected).await.unwrap();
        let filled: Decimal = events(&client)
            .await
            .into_iter()
            .filter_map(|event| match event {
                ExecutionEvent::Fill { quantity, .. } => Some(quantity.0),
                _ => None,
            })
            .sum();
        assert_eq!(filled, Decimal::from(2));
    }

    #[tokio::test]
    async fn simulated_review_depth_decrease_reduces_unspent_liquidity() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(4));
        client.place_order(intent.clone()).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(10, 1, hft_core::now_micros()))
            .await
            .unwrap();
        events(&client).await;
        intent.quantity = Quantity(Decimal::from(6));
        client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(8, 2, hft_core::now_micros()))
            .await
            .unwrap();
        let filled: Decimal = events(&client)
            .await
            .into_iter()
            .filter_map(|event| match event {
                ExecutionEvent::Fill { quantity, .. } => Some(quantity.0),
                _ => None,
            })
            .sum();
        assert_eq!(filled, Decimal::from(4));
    }

    #[tokio::test]
    async fn simulated_review_tracks_level_removal_while_no_order_is_eligible() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(101)));
        intent.quantity = Quantity(Decimal::from(2));
        client.place_order(intent.clone()).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 1, hft_core::now_micros()))
            .await
            .unwrap();
        events(&client).await;
        assert!(client.list_open_orders().await.unwrap().is_empty());
        let mut removed = book_view(2, 2, hft_core::now_micros());
        let book = Arc::make_mut(removed.orderbooks.values_mut().next().unwrap());
        book.ask_prices.remove(0);
        book.ask_quantities.remove(0);
        tick(&client, &removed).await.unwrap();
        client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 3, hft_core::now_micros()))
            .await
            .unwrap();
        let filled: Decimal = events(&client)
            .await
            .into_iter()
            .filter_map(|event| match event {
                ExecutionEvent::Fill { quantity, .. } => Some(quantity.0),
                _ => None,
            })
            .sum();
        assert_eq!(filled, Decimal::from(2));
    }

    #[tokio::test]
    async fn stale_book_and_event_backpressure_cannot_commit_unreported_fills() {
        let mut client = SimulatedExecutionClient::new_with_event_queue_capacity(VenueId::MOCK, 2);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(102)));
        intent.quantity = Quantity(Decimal::from(3));
        client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(
            &client,
            &book_view(2, 1, hft_core::now_micros() - 2_000_000),
        )
        .await
        .unwrap();
        assert!(events(&client).await.is_empty());
        assert!(tick(&client, &book_view(2, 2, hft_core::now_micros()))
            .await
            .is_err());
        assert!(
            events(&client).await.is_empty(),
            "two fills plus completion need three permits"
        );
        assert_eq!(
            client.list_open_orders().await.unwrap()[0]
                .filled_quantity
                .0,
            Decimal::ZERO
        );
        assert_eq!(client.dropped_events(), 1);
    }
    #[tokio::test]
    async fn sell_limits_use_bids_and_book_regression_cannot_replenish_depth() {
        let mut client = SimulatedExecutionClient::new(VenueId::MOCK);
        client.fill_delay_ms = 5_000;
        bind_book(&client);
        let mut intent = test_intent();
        intent.side = Side::Sell;
        intent.order_type = OrderType::Limit;
        intent.time_in_force = TimeInForce::GTC;
        intent.price = Some(Price(Decimal::from(100)));
        let id = client.place_order(intent).await.unwrap();
        events(&client).await;
        tick(&client, &book_view(2, 5, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());
        client
            .modify_order(&id, None, Some(Price(Decimal::from(99))))
            .await
            .unwrap();
        events(&client).await;
        tick(&client, &book_view(20, 4, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(
            events(&client).await.is_empty(),
            "regressed sequence is not fresh liquidity"
        );
        tick(&client, &book_view(2, 6, hft_core::now_micros()))
            .await
            .unwrap();
        assert!(events(&client).await.iter().any(|event| matches!(event,
            ExecutionEvent::Fill { price, quantity, .. } if price.0 == Decimal::from(99) && quantity.0 == Decimal::ONE)));
        client.disconnect().await.unwrap();
        assert!(client.place_order(test_intent()).await.is_err());
    }

    fn linear_book_view(bid: i64, ask: i64, sequence: u64, received_at: u64) -> MarketView {
        let symbol = Symbol::new("BTCUSDT");
        let mut book = engine::aggregation::TopNSnapshot::new(symbol.clone(), 5);
        book.sequence = sequence;
        book.generation = 1;
        book.local_receive = Some(hft_core::LocalReceiveTimestamp::new(received_at));
        book.bid_prices.push(Price(Decimal::from(bid)));
        book.bid_quantities.push(Quantity(Decimal::from(10)));
        book.ask_prices.push(Price(Decimal::from(ask)));
        book.ask_quantities.push(Quantity(Decimal::from(10)));
        MarketView {
            orderbooks: [(
                VenueSymbol::new(VenueId::BYBIT_LINEAR, symbol),
                Arc::new(book),
            )]
            .into_iter()
            .collect(),
            arbitrage_opportunities: vec![],
            timestamp: received_at,
            version: sequence,
        }
    }

    fn linear_intent(side: Side, price: Decimal, qty: Decimal, tif: TimeInForce) -> OrderIntent {
        let mut intent = OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side,
                quantity: Quantity(qty),
                order_type: OrderType::Limit,
                price: Some(Price(price)),
                time_in_force: tif,
                strategy_id: "gbdt-wick".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        );
        intent.product_type = hft_core::ProductType::Perp;
        intent
    }

    fn make_trade(px: Decimal, ts: u64) -> ports::Trade {
        ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: ts,
            price: Price(px),
            quantity: Quantity(Decimal::ONE),
            side: Side::Sell,
            trade_id: format!("t-{ts}"),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: Default::default(),
            aggregate: None,
        }
    }

    #[tokio::test]
    async fn trade_through_enforces_250ms_latency_strict_cross_and_vip0_maker_fee() {
        let mut client = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
        );
        let now = hft_core::now_micros();
        let view = linear_book_view(100, 101, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        let t_place = Instant::now();
        let order_id = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(98),
                Decimal::from(2),
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        // Cancel background matcher so this test drives time deterministically.
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        let placed_events = events(&client).await;
        assert_eq!(placed_events.len(), 1);
        assert!(matches!(placed_events[0], ExecutionEvent::OrderNew { .. }));

        // At +100ms (<250ms fill_delay), trade at 97 does NOT fill.
        client
            .process_trade_at(
                &make_trade(Decimal::from(97), now + 100_000),
                &view,
                t_place + Duration::from_millis(100),
                now + 100_000,
            )
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());

        // At +260ms (>=250ms), order activates (OrderAck); exact touch at 98.0 does NOT fill!
        client
            .process_trade_at(
                &make_trade(Decimal::from(98), now + 260_000),
                &view,
                t_place + Duration::from_millis(260),
                now + 260_000,
            )
            .await
            .unwrap();
        let evs = events(&client).await;
        assert!(matches!(
            evs.as_slice(),
            [ExecutionEvent::OrderAck { order_id: id, .. }] if *id == order_id
        ));

        // Strict trade-through at 97.99 DOES fill at 98.0 with exact 2.0 bps VIP0 maker fee!
        client
            .process_trade_at(
                &make_trade(Decimal::new(9799, 2), now + 300_000),
                &view,
                t_place + Duration::from_millis(300),
                now + 300_000,
            )
            .await
            .unwrap();
        let fill_evs = events(&client).await;
        assert_eq!(fill_evs.len(), 3);
        assert!(matches!(
            &fill_evs[0],
            ExecutionEvent::Fill { price, quantity, .. }
            if price.0 == Decimal::from(98) && quantity.0 == Decimal::from(2)
        ));
        // Notional = 98 * 2 = 196; 2.0 bps = 196 * 2 / 10000 = 0.0392
        assert!(matches!(
            &fill_evs[1],
            ExecutionEvent::FeeCharged { amount, .. }
            if *amount == Decimal::new(392, 4)
        ));
        assert!(matches!(
            &fill_evs[2],
            ExecutionEvent::OrderCompleted { .. }
        ));
        assert!(client.list_open_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn trade_through_post_only_rejects_bbo_cross_and_enforces_250ms_cancel_race() {
        let mut client = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
        );
        let now = hft_core::now_micros();
        let view = linear_book_view(100, 101, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        // PostOnly BUY at ask1=101 must be rejected on arrival.
        let t0 = Instant::now();
        let bad_buy = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(101),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t0 + Duration::from_millis(260), now + 260_000)
            .await
            .unwrap();
        let rej = events(&client).await;
        assert!(matches!(
            rej.as_slice(),
            [ExecutionEvent::OrderReject { order_id, .. }] if *order_id == bad_buy
        ));

        // PostOnly SELL at 105 rests, then cancel is requested -> fills during 250ms cancel-race!
        let t1 = Instant::now();
        let tp_id = client
            .place_order(linear_intent(
                Side::Sell,
                Decimal::from(105),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t1 + Duration::from_millis(260), now + 500_000)
            .await
            .unwrap();
        events(&client).await;

        let t_cancel = Instant::now();
        client.cancel_order(&tp_id).await.unwrap();
        // Order must STILL be open immediately after cancel request (250ms cancel-race window).
        assert_eq!(client.list_open_orders().await.unwrap().len(), 1);
        // Touch at 105 does NOT fill; strict cross at 105.01 at +100ms DOES fill during cancel race!
        client
            .process_trade_at(
                &make_trade(Decimal::new(10501, 2), now + 600_000),
                &view,
                t_cancel + Duration::from_millis(100),
                now + 600_000,
            )
            .await
            .unwrap();
        let race_evs = events(&client).await;
        assert!(race_evs
            .iter()
            .any(|e| matches!(e, ExecutionEvent::Fill { order_id, .. } if *order_id == tp_id)));
        assert!(client.list_open_orders().await.unwrap().is_empty());

        // Second order canceled and NOT traded through before +260ms -> cancels cleanly.
        let t2 = Instant::now();
        let resting_id = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(95),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t2 + Duration::from_millis(260), now + 900_000)
            .await
            .unwrap();
        events(&client).await;
        let t_c2 = Instant::now();
        client.cancel_order(&resting_id).await.unwrap();
        client
            .tick_at(&view, t_c2 + Duration::from_millis(260), now + 1_200_000)
            .await
            .unwrap();
        let cancel_evs = events(&client).await;
        assert!(matches!(
            cancel_evs.as_slice(),
            [ExecutionEvent::OrderCanceled { order_id, .. }] if *order_id == resting_id
        ));
    }

    #[tokio::test]
    async fn trade_through_limit_ioc_fills_at_bbo_with_vip0_taker_fee_or_cancels_on_miss() {
        let mut client = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
        );
        let now = hft_core::now_micros();
        let view = linear_book_view(100, 101, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        // Marketable Limit IOC SELL at 98.5 (<= bid1=100) fills at bid1=100 with 5.5 bps taker fee!
        let t0 = Instant::now();
        client
            .place_order(linear_intent(
                Side::Sell,
                Decimal::new(985, 1),
                Decimal::from(2),
                TimeInForce::IOC,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t0 + Duration::from_millis(260), now + 260_000)
            .await
            .unwrap();
        let evs = events(&client).await;
        assert_eq!(evs.len(), 3);
        assert!(matches!(
            &evs[0],
            ExecutionEvent::Fill { price, quantity, .. }
            if price.0 == Decimal::from(100) && quantity.0 == Decimal::from(2)
        ));
        // Notional = 200; 5.5 bps = 200 * 5.5 / 10000 = 0.11
        assert!(matches!(
            &evs[1],
            ExecutionEvent::FeeCharged { amount, .. }
            if *amount == Decimal::new(11, 2)
        ));
        assert!(matches!(&evs[2], ExecutionEvent::OrderCompleted { .. }));

        // Non-marketable Limit IOC SELL at 102 (> bid1=100) misses -> OrderCanceled!
        let t1 = Instant::now();
        let miss_id = client
            .place_order(linear_intent(
                Side::Sell,
                Decimal::from(102),
                Decimal::from(2),
                TimeInForce::IOC,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t1 + Duration::from_millis(260), now + 520_000)
            .await
            .unwrap();
        let miss_evs = events(&client).await;
        assert!(matches!(
            miss_evs.as_slice(),
            [ExecutionEvent::OrderCanceled { order_id, .. }] if *order_id == miss_id
        ));
    }

    #[tokio::test]
    async fn trade_through_reduce_only_guard_prevents_cancel_race_short_flip() {
        let mut client = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig {
                fill_delay_ms: 100,
                cancel_delay_ms: 250,
                ..Default::default()
            },
        );
        let now = hft_core::now_micros();
        let view = linear_book_view(99, 100, 1, now);
        assert!(client
            .market
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        let make_envelope =
            |side: Side, price: Decimal, qty: Decimal, tif: TimeInForce, reduce_only: bool| {
                let mut lifecycle = ports::OrderIntentLifecycle::new(now, u64::MAX);
                lifecycle.reduce_only = reduce_only;
                lifecycle.max_latency_us = Some(60_000_000);
                lifecycle.max_slippage_bps = Some(250);
                lifecycle.max_order_notional = Some(Decimal::from(1_000));
                lifecycle.max_order_quantity = Some(Decimal::from(100));
                let ref_px = match side {
                    Side::Buy => Decimal::from(100),
                    Side::Sell => Decimal::from(99),
                };
                let mut env = ports::OrderIntentEnvelope::new(
                    linear_intent(side, price, qty, tif),
                    lifecycle,
                );
                env.price_reference = Some(ports::ExecutionPriceReference {
                    venue: VenueId::BYBIT_LINEAR,
                    symbol: Symbol::new("BTCUSDT"),
                    side,
                    price: Price(ref_px),
                    book_sequence: 1,
                    received_at: hft_core::LocalReceiveTimestamp::new(now),
                });
                env
            };

        // 1. Reduce-only SELL on flat simulated position must be rejected cleanly at placement.
        let flat_ro = make_envelope(
            Side::Sell,
            Decimal::from(98),
            Decimal::from(2),
            TimeInForce::IOC,
            true,
        );
        assert!(client.place_order_envelope(&flat_ro).await.is_err());

        // 2. Fill a LONG 2.0 entry bid at 98.0 via strict trade-through at 97.99.
        let t0 = Instant::now();
        let entry_env = make_envelope(
            Side::Buy,
            Decimal::from(98),
            Decimal::from(2),
            TimeInForce::PostOnly,
            false,
        );
        client.place_order_envelope(&entry_env).await.unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .process_trade_at(
                &make_trade(Decimal::new(9799, 2), now + 150_000),
                &view,
                t0 + Duration::from_millis(150),
                now + 150_000,
            )
            .await
            .unwrap();
        events(&client).await;
        assert_eq!(
            client.simulated_position(&Symbol::new("BTCUSDT")).await,
            Decimal::from(2)
        );

        // 3. Place resting reduce-only TP SELL (qty=2 @ 100) AND simultaneously an in-flight
        //    reduce-only IOC SELL (qty=2 @ 97) simulating a cancel race before TP fills.
        let t1 = Instant::now();
        let tp_env = make_envelope(
            Side::Sell,
            Decimal::from(100),
            Decimal::from(2),
            TimeInForce::PostOnly,
            true,
        );
        let tp_id = client.place_order_envelope(&tp_env).await.unwrap();
        let ioc_env = make_envelope(
            Side::Sell,
            Decimal::from(97),
            Decimal::from(2),
            TimeInForce::IOC,
            true,
        );
        let ioc_id = client.place_order_envelope(&ioc_env).await.unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;

        // Activate TP first (make IOC eligible later to test TP filling before IOC executes).
        {
            let mut st = client.state.lock().await;
            st.orders.get_mut(&ioc_id).unwrap().eligible_at = t1 + Duration::from_millis(200);
        }
        // Cancel TP with 250ms cancel delay; before cancel takes effect, trade prints 100.05 -> TP fills!
        client.cancel_order(&tp_id).await.unwrap();
        client
            .process_trade_at(
                &make_trade(Decimal::new(10005, 2), now + 300_000),
                &view,
                t1 + Duration::from_millis(150),
                now + 300_000,
            )
            .await
            .unwrap();
        let tp_evs = events(&client).await;
        assert!(tp_evs
            .iter()
            .any(|e| matches!(e, ExecutionEvent::Fill { order_id, .. } if *order_id == tp_id)));
        assert_eq!(
            client.simulated_position(&Symbol::new("BTCUSDT")).await,
            Decimal::ZERO
        );

        // Now IOC SELL becomes eligible while simulated position is already 0 -> MUST emit OrderReject
        // and NEVER flip short!
        client
            .tick_at(&view, t1 + Duration::from_millis(250), now + 400_000)
            .await
            .unwrap();
        let ioc_evs = events(&client).await;
        assert!(matches!(
            ioc_evs.as_slice(),
            [ExecutionEvent::OrderReject { order_id, .. }] if *order_id == ioc_id
        ));
        assert_eq!(
            client.simulated_position(&Symbol::new("BTCUSDT")).await,
            Decimal::ZERO,
            "simulated position must never flip short on cancel-race TP + IOC"
        );
    }

    #[tokio::test]
    async fn trade_through_matcher_detaches_on_closed_trade_channel_without_busy_spin() {
        let mut client = SimulatedExecutionClient::with_trade_through_paper(
            VenueId::BYBIT_LINEAR,
            TradeThroughPaperConfig::default(),
        );
        let now = hft_core::now_micros();
        let view = linear_book_view(99, 100, 1, now);
        assert!(client
            .market
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view)))
            .is_ok());
        let (trade_tx, trade_rx) = broadcast::channel::<ports::Trade>(16);
        assert!(client.bind_trade_receiver(trade_rx));
        client.connected.store(true, Ordering::Release);
        let stream = client.execution_stream().await.unwrap();

        client.start_matcher();
        assert!(client.is_matcher_running());

        // Drop the broadcast sender -> RecvError::Closed must be handled ONCE (detached, zero busy-spin).
        drop(trade_tx);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            client.trade_stream_closed_count(),
            1,
            "Closed trade broadcast must detach receiver cleanly without spinning"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            client.trade_stream_closed_count(),
            1,
            "detached trade receiver must never re-poll or busy-spin"
        );

        // Dropping the execution event receiver stops the matcher task cleanly.
        drop(stream);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !client.is_matcher_running(),
            "matcher task must exit cleanly once event stream consumer is dropped"
        );
    }

    fn make_trade_with_qty_and_recv(
        px: Decimal,
        qty: Decimal,
        exchange_ts_us: u64,
        local_recv_us: u64,
        id: &str,
    ) -> ports::Trade {
        ports::Trade {
            symbol: Symbol::new("BTCUSDT"),
            timestamp: exchange_ts_us,
            price: Price(px),
            quantity: Quantity(qty),
            side: Side::Sell,
            trade_id: id.to_string(),
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: hft_core::MarketDataTimestamps {
                exchange_event: Some(hft_core::ExchangeEventTimestamp::new(exchange_ts_us)),
                exchange_trade: Some(hft_core::ExchangeTradeTimestamp::new(exchange_ts_us)),
                local_receive: Some(hft_core::LocalReceiveTimestamp::new(local_recv_us)),
                exchange_publish: None,
            },
            aggregate: None,
        }
    }

    #[test]
    fn trade_through_default_serde_is_backward_compatible_with_pr1488() {
        let legacy_yaml = r#"
fill_delay_ms: 250
cancel_delay_ms: 250
post_only_reject_on_cross: true
strict_trade_through: true
maker_fee_bps: "2.0"
taker_fee_bps: "5.5"
"#;
        let parsed: TradeThroughPaperConfig =
            serde_yaml::from_str(legacy_yaml).expect("legacy yaml must parse");
        assert_eq!(parsed, TradeThroughPaperConfig::default());
        assert_eq!(parsed.fill_model, TradeThroughFillModel::Binary);
        assert_eq!(parsed.tp_queue_ahead_usd, None);
        assert_eq!(parsed.min_partial_fill_notional_usd, Decimal::ZERO);
        assert!(parsed.symbol_qty_steps.is_empty());
        assert_eq!(parsed.burst_extra_delay_ms, 0);
        assert_eq!(parsed.burst_trade_rate_per_sec, 0);
        assert_eq!(parsed.burst_feed_lag_threshold_ms, 0);
        assert_eq!(parsed.feed_lag_delay_multiplier, 0.0);

        // Guard constructors clamp negative queue and zero power safely.
        assert_eq!(
            TradeThroughFillModel::fifo_partial(Decimal::from(-100)),
            TradeThroughFillModel::FifoPartial {
                queue_ahead_usd: Decimal::ZERO
            }
        );
        assert_eq!(
            TradeThroughFillModel::power_prob_partial(Decimal::from(-50), 0),
            TradeThroughFillModel::PowerProbPartial {
                queue_ahead_usd: Decimal::ZERO,
                power: 1
            }
        );
    }

    #[tokio::test]
    async fn fifo_partial_quantizes_snaps_dust_fixes_cumulative_completed_and_records_missed_touch()
    {
        let mut qty_steps = HashMap::new();
        qty_steps.insert(Symbol::new("BTCUSDT"), Decimal::new(1, 2)); // 0.01
        let cfg = TradeThroughPaperConfig {
            fill_delay_ms: 100,
            cancel_delay_ms: 100,
            fill_model: TradeThroughFillModel::fifo_partial(Decimal::from(5_000)),
            min_partial_fill_notional_usd: Decimal::from(5),
            symbol_qty_steps: qty_steps,
            ..Default::default()
        };
        let mut client =
            SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, cfg);
        let now = hft_core::now_micros();
        let view = linear_book_view(101, 102, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        // Order 1: BUY 1.0 @ 100.
        let t0 = Instant::now();
        let o1 = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(100),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;

        // Print 1: $4,000 <= $5,000 queue ahead -> activates OrderAck, zero fill.
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(99),
                    Decimal::from(40),
                    now + 150_000,
                    now + 150_000,
                    "p1",
                ),
                &view,
                t0 + Duration::from_millis(150),
                now + 150_000,
            )
            .await
            .unwrap();
        let evs1 = events(&client).await;
        assert!(matches!(evs1.as_slice(), [ExecutionEvent::OrderAck { .. }]));

        // Print 2: $1,060 -> cum = $5,020 (excess = $20 -> 0.20 BTC) -> partial fill WITHOUT OrderCompleted!
        // Note: 99 * 40 = 3960; need 1060 / 99 = 10.707... Use px=100-1=99? Let's use exact $1,060: px=50? No, use px=99, qty=10.72 -> 1061.28; cum = 5021.28 -> excess = 21.28 -> 0.21!
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(99),
                    Decimal::new(1072, 2),
                    now + 200_000,
                    now + 200_000,
                    "p2",
                ),
                &view,
                t0 + Duration::from_millis(200),
                now + 200_000,
            )
            .await
            .unwrap();
        let evs2 = events(&client).await;
        assert_eq!(
            evs2.len(),
            2,
            "partial fill must emit [Fill, FeeCharged] only"
        );
        assert!(matches!(
            &evs2[0],
            ExecutionEvent::Fill { order_id, price, quantity, .. }
            if *order_id == o1 && price.0 == Decimal::from(100) && quantity.0 == Decimal::new(21, 2)
        ));
        assert!(matches!(&evs2[1], ExecutionEvent::FeeCharged { .. }));
        assert_eq!(client.telemetry_snapshot().partial_fill_count, 1);
        let open = client.list_open_orders().await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].status, OrderStatus::PartiallyFilled);
        assert_eq!(open[0].remaining_quantity.0, Decimal::new(79, 2));

        // Print 3: add $75 -> cum = $5,096.28 -> excess = $96.28 -> raw 0.96 -> remaining_after = 0.04 ($4 < $5 min_notional!)
        // Must snap to full remaining 0.79 and emit OrderCompleted with CUMULATIVE total_filled = 1.0!
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(75),
                    Decimal::ONE,
                    now + 250_000,
                    now + 250_000,
                    "p3",
                ),
                &view,
                t0 + Duration::from_millis(250),
                now + 250_000,
            )
            .await
            .unwrap();
        let evs3 = events(&client).await;
        assert_eq!(evs3.len(), 3);
        assert!(matches!(
            &evs3[0],
            ExecutionEvent::Fill { quantity, .. } if quantity.0 == Decimal::new(79, 2)
        ));
        assert!(matches!(
            &evs3[2],
            ExecutionEvent::OrderCompleted { final_price, total_filled, .. }
            if final_price.0 == Decimal::from(100) && total_filled.0 == Decimal::ONE
        ));
        assert!(client.list_open_orders().await.unwrap().is_empty());

        // Order 2: BUY 1.0 @ 95 -> trade through $3,000 (< $5,000 queue) -> cancel -> missed_touch_queue_count == 1!
        let t1 = Instant::now();
        let o2 = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(95),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(94),
                    Decimal::from(30),
                    now + 400_000,
                    now + 400_000,
                    "p4",
                ),
                &view,
                t1 + Duration::from_millis(150),
                now + 400_000,
            )
            .await
            .unwrap();
        events(&client).await;
        let t_c = Instant::now();
        client.cancel_order(&o2).await.unwrap();
        client
            .tick_at(&view, t_c + Duration::from_millis(150), now + 600_000)
            .await
            .unwrap();
        let cancel_evs = events(&client).await;
        assert!(matches!(
            cancel_evs.as_slice(),
            [ExecutionEvent::OrderCanceled { order_id, .. }] if *order_id == o2
        ));
        assert_eq!(client.telemetry_snapshot().missed_touch_queue_count, 1);
    }

    #[tokio::test]
    async fn power_prob_partial_respects_tp_queue_cancel_race_and_telemetry_counters() {
        let mut qty_steps = HashMap::new();
        qty_steps.insert(Symbol::new("BTCUSDT"), Decimal::new(1, 1)); // 0.1
        let cfg = TradeThroughPaperConfig {
            fill_delay_ms: 100,
            cancel_delay_ms: 250,
            fill_model: TradeThroughFillModel::rsi_r11_power_prob(),
            tp_queue_ahead_usd: Some(Decimal::from(10_000)),
            min_partial_fill_notional_usd: Decimal::from(5),
            symbol_qty_steps: qty_steps,
            ..Default::default()
        };
        let mut client =
            SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, cfg);
        let now = hft_core::now_micros();
        let view = linear_book_view(100, 101, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        // 1. PostOnly cross increments post_only_reject_count.
        let t0 = Instant::now();
        let _bad = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(101),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .tick_at(&view, t0 + Duration::from_millis(150), now + 150_000)
            .await
            .unwrap();
        events(&client).await;
        assert_eq!(client.telemetry_snapshot().post_only_reject_count, 1);

        // 2. Entry BUY 1.0 @ 98 (Q = $5,000, power = 2):
        //    V = $2,500 -> (2500 / 7500)^2 = 0.1111 -> quantized 0.1 partial fill!
        //    Then cancel order -> during 250ms cancel race, V += $5,000 (cum = $7,500, frac = 0.36 -> 0.3, delta = 0.2)!
        //    Then cancel_effective_at -> OrderCanceled for remaining 0.7!
        let t1 = Instant::now();
        let bid = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(98),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(95),
                    Decimal::from(27), // $2,565 -> frac = (2565/7565)^2 = 0.1149 -> 0.1
                    now + 300_000,
                    now + 300_000,
                    "pp-1",
                ),
                &view,
                t1 + Duration::from_millis(150),
                now + 300_000,
            )
            .await
            .unwrap();
        let evs1 = events(&client).await;
        assert!(evs1.iter().any(|e| matches!(
            e,
            ExecutionEvent::Fill { quantity, .. } if quantity.0 == Decimal::new(1, 1)
        )));

        let t_cancel = Instant::now();
        client.cancel_order(&bid).await.unwrap();
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(95),
                    Decimal::from(53), // +$5,035 -> cum = $7,600 -> frac = (7600/12600)^2 = 0.3638 -> 0.3, delta = 0.2!
                    now + 400_000,
                    now + 400_000,
                    "pp-race",
                ),
                &view,
                t_cancel + Duration::from_millis(100),
                now + 400_000,
            )
            .await
            .unwrap();
        let race_evs = events(&client).await;
        assert!(race_evs.iter().any(|e| matches!(
            e,
            ExecutionEvent::Fill { quantity, .. } if quantity.0 == Decimal::new(2, 1)
        )));
        assert_eq!(client.telemetry_snapshot().cancel_race_fill_count, 1);
        assert_eq!(client.telemetry_snapshot().partial_fill_count, 2);

        client
            .tick_at(&view, t_cancel + Duration::from_millis(300), now + 600_000)
            .await
            .unwrap();
        let cancel_evs = events(&client).await;
        assert!(matches!(
            cancel_evs.as_slice(),
            [ExecutionEvent::OrderCanceled { order_id, .. }] if *order_id == bid
        ));
        assert_eq!(
            client.simulated_position(&Symbol::new("BTCUSDT")).await,
            Decimal::new(3, 1)
        );

        // 3. Reduce-only TP SELL 0.3 @ 105 uses tp_queue_ahead_usd = $10,000 (not $5,000):
        //    V = $5,000 -> under Q=$10k: (5000/15000)^2 = 0.1111 -> 0.3 * 0.1111 = 0.033 -> floored to 0.1 step = 0.0 (no fill!)
        //    (Under Q=$5k it would have been 0.25 -> 0.075, and at V=$10,000: Q=$10k gives 0.25*0.3=0.075 -> 0, whereas Q=$5k would fill 0.1!)
        let mut lifecycle = ports::OrderIntentLifecycle::new(now, u64::MAX);
        lifecycle.reduce_only = true;
        lifecycle.max_latency_us = Some(60_000_000);
        lifecycle.max_slippage_bps = Some(250);
        lifecycle.max_order_notional = Some(Decimal::from(1_000));
        lifecycle.max_order_quantity = Some(Decimal::from(100));
        let mut tp_env = ports::OrderIntentEnvelope::new(
            linear_intent(
                Side::Sell,
                Decimal::from(105),
                Decimal::new(3, 1),
                TimeInForce::PostOnly,
            ),
            lifecycle,
        );
        tp_env.price_reference = Some(ports::ExecutionPriceReference {
            venue: VenueId::BYBIT_LINEAR,
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Sell,
            price: Price(Decimal::from(100)),
            book_sequence: 1,
            received_at: hft_core::LocalReceiveTimestamp::new(now),
        });
        let t_tp = Instant::now();
        let _tp = client.place_order_envelope(&tp_env).await.unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(106),
                    Decimal::from(94), // $9,964 -> under Q=$10k: (9964/19964)^2 = 0.249 -> 0.0747 -> 0.0 (vs Q=$5k: 0.443 -> 0.1!)
                    now + 750_000,
                    now + 750_000,
                    "tp-1",
                ),
                &view,
                t_tp + Duration::from_millis(150),
                now + 750_000,
            )
            .await
            .unwrap();
        let tp_evs = events(&client).await;
        assert!(
            matches!(tp_evs.as_slice(), [ExecutionEvent::OrderAck { .. }]),
            "tp_queue_ahead_usd=$10k must require higher trade-through volume than entry Q=$5k"
        );
    }

    #[tokio::test]
    async fn burst_latency_monotonic_rate_and_skew_proof_rolling_min_lag() {
        // Subcase A: Monotonic 1s trade-rate burst applies symmetrically to place, cancel, modify.
        let cfg_rate = TradeThroughPaperConfig {
            fill_delay_ms: 250,
            cancel_delay_ms: 250,
            burst_extra_delay_ms: 500,
            burst_trade_rate_per_sec: 5,
            ..Default::default()
        };
        let mut client =
            SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, cfg_rate);
        let now = hft_core::now_micros();
        let view = linear_book_view(100, 101, 1, now);
        assert!(client
            .market_binding()
            .set(Arc::new(snapshot::ArcSwapPublisher::new(view.clone())))
            .is_ok());
        client.connected.store(true, Ordering::Release);

        let t0 = Instant::now();
        for i in 0..4u64 {
            client
                .process_trade_at(
                    &make_trade_with_qty_and_recv(
                        Decimal::from(100),
                        Decimal::ONE,
                        now + i * 10_000,
                        now + i * 10_000,
                        &format!("r-{i}"),
                    ),
                    &view,
                    t0 + Duration::from_millis(i * 10),
                    now + i * 10_000,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            client
                .burst_extra_delay_ms_at(&Symbol::new("BTCUSDT"), t0 + Duration::from_millis(50))
                .await,
            0
        );
        // 5th trade within 1s crosses threshold -> +500ms!
        client
            .process_trade_at(
                &make_trade_with_qty_and_recv(
                    Decimal::from(100),
                    Decimal::ONE,
                    now + 50_000,
                    now + 50_000,
                    "r-4",
                ),
                &view,
                t0 + Duration::from_millis(50),
                now + 50_000,
            )
            .await
            .unwrap();
        assert_eq!(
            client
                .burst_extra_delay_ms_at(&Symbol::new("BTCUSDT"), t0 + Duration::from_millis(60))
                .await,
            500
        );
        // Expires cleanly after 1s monotonic window.
        assert_eq!(
            client
                .burst_extra_delay_ms_at(&Symbol::new("BTCUSDT"), t0 + Duration::from_millis(1_100))
                .await,
            0
        );

        // Re-arm burst at Instant::now() and verify place_order + modify_order + cancel_order apply +500ms (= 750ms total)!
        let t_burst = Instant::now();
        for i in 0..5u64 {
            client
                .process_trade_at(
                    &make_trade_with_qty_and_recv(
                        Decimal::from(100),
                        Decimal::ONE,
                        now + 100_000 + i * 1_000,
                        now + 100_000 + i * 1_000,
                        &format!("rb-{i}"),
                    ),
                    &view,
                    t_burst,
                    now + 100_000 + i * 1_000,
                )
                .await
                .unwrap();
        }
        let oid = client
            .place_order(linear_intent(
                Side::Buy,
                Decimal::from(98),
                Decimal::ONE,
                TimeInForce::PostOnly,
            ))
            .await
            .unwrap();
        if let Some(task) = client.matcher.take() {
            task.abort();
        }
        events(&client).await;
        // At +300ms (past 250ms base, before 750ms burst): MUST NOT activate yet!
        client
            .tick_at(&view, t_burst + Duration::from_millis(300), now + 400_000)
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());
        // At +800ms (past 750ms burst): activates!
        client
            .tick_at(&view, t_burst + Duration::from_millis(800), now + 900_000)
            .await
            .unwrap();
        assert!(matches!(
            events(&client).await.as_slice(),
            [ExecutionEvent::OrderAck { .. }]
        ));
        client
            .modify_order(&oid, None, Some(Price(Decimal::from(97))))
            .await
            .unwrap();
        events(&client).await;
        client.cancel_order(&oid).await.unwrap();
        // Cancel at +300ms: MUST NOT finalize yet (needs 750ms)!
        client
            .tick_at(&view, t_burst + Duration::from_millis(300), now + 1_200_000)
            .await
            .unwrap();
        assert!(events(&client).await.is_empty());
        // Cancel at +850ms: finalizes!
        client
            .tick_at(&view, t_burst + Duration::from_millis(850), now + 1_750_000)
            .await
            .unwrap();
        assert!(matches!(
            events(&client).await.as_slice(),
            [ExecutionEvent::OrderCanceled { .. }]
        ));
        assert_eq!(client.telemetry_snapshot().burst_latency_applied_count, 3);

        // Subcase B: Clock-skew proof rolling-min lag trigger (+150ms positive & -150ms negative skew!).
        for skew_ms in [150_i64, -150_i64] {
            let cfg_lag = TradeThroughPaperConfig {
                burst_extra_delay_ms: 400,
                burst_feed_lag_threshold_ms: 100,
                feed_lag_delay_multiplier: 2.0,
                max_burst_extra_delay_ms: 700,
                ..Default::default()
            };
            let lag_client =
                SimulatedExecutionClient::with_trade_through_paper(VenueId::BYBIT_LINEAR, cfg_lag);
            let t_lag = Instant::now();
            let base_exch_us: i64 = 1_765_152_000_000_000;
            // Calm market (20ms true RTT + host skew): baseline learns (20 + skew_ms), excess_lag == 0 -> NO false trigger!
            for i in 0..5_i64 {
                let exch = (base_exch_us + i * 100_000) as u64;
                let local = (base_exch_us + i * 100_000 + (20 + skew_ms) * 1_000) as u64;
                lag_client
                    .process_trade_at(
                        &make_trade_with_qty_and_recv(
                            Decimal::from(100),
                            Decimal::ONE,
                            exch,
                            local,
                            &format!("calm-{skew_ms}-{i}"),
                        ),
                        &view,
                        t_lag + Duration::from_millis((i as u64) * 100),
                        local,
                    )
                    .await
                    .unwrap();
            }
            assert_eq!(
                lag_client
                    .burst_extra_delay_ms_at(
                        &Symbol::new("BTCUSDT"),
                        t_lag + Duration::from_millis(450)
                    )
                    .await,
                0,
                "constant host clock skew ({skew_ms}ms) must never false-trigger burst mode"
            );

            // Real +200ms exchange feed-lag spike: excess_lag == 200ms -> 400 + 2.0*200 = 800ms, clamped to max=700ms!
            let spike_exch = (base_exch_us + 500_000) as u64;
            let spike_local = (base_exch_us + 500_000 + (220 + skew_ms) * 1_000) as u64;
            lag_client
                .process_trade_at(
                    &make_trade_with_qty_and_recv(
                        Decimal::from(100),
                        Decimal::ONE,
                        spike_exch,
                        spike_local,
                        &format!("spike-{skew_ms}"),
                    ),
                    &view,
                    t_lag + Duration::from_millis(500),
                    spike_local,
                )
                .await
                .unwrap();
            assert_eq!(
                lag_client
                    .burst_extra_delay_ms_at(
                        &Symbol::new("BTCUSDT"),
                        t_lag + Duration::from_millis(550)
                    )
                    .await,
                700,
                "real +200ms excess feed lag must trigger under {skew_ms}ms skew and clamp to max_burst_extra_delay_ms"
            );
        }
    }
}
