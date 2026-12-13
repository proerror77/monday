#![forbid(unsafe_code)]

use std::str::FromStr;
use std::sync::{Arc, Mutex};

use engine::aggregation::{MarketView, TopNSnapshot};
use engine::latency_monitor::{LatencyMonitor, LatencyMonitorConfig};
use engine::{Engine, EngineConfig};
use hft_core::{
    now_micros, AccountId, ExchangeEventTimestamp, LocalReceiveTimestamp, MarketDataTimestamps,
    OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce, Timestamp, VenueId,
    VenueSymbol,
};
use ports::{
    AccountView, BookLevel, BookUpdate, ExecutionClient, ExecutionEvent, LedgerReadView,
    MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope, OrderIntentSpec, Strategy,
    StrategyContext, Trade,
};
use runtime::replay::{ReplayConfig, ReplayDriver, ReplayTapeFrame, TapeLoadStats};
use runtime::system_builder::{
    ClockMode, ReplayClockSource, SimulatedExecutionClient, SimulatedExecutionConfig,
    TradeThroughFillModel, TradeThroughPaperConfig,
};
use rust_decimal::Decimal;
use snapshot::SnapshotPublisher;

fn dec(raw: &str) -> Decimal {
    Decimal::from_str(raw).expect("valid decimal literal")
}

fn ts_meta(ts_us: Timestamp) -> MarketDataTimestamps {
    MarketDataTimestamps {
        exchange_event: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_publish: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_trade: None,
        local_receive: Some(LocalReceiveTimestamp::new(ts_us)),
    }
}

fn snap(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq: u64,
    bbo_qty: (&str, &str, &str),
    is_synthetic: bool,
) -> MarketEvent {
    let (bid, ask, qty) = bbo_qty;
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(dec(bid)),
            quantity: Quantity(dec(qty)),
        }],
        asks: vec![BookLevel {
            price: Price(dec(ask)),
            quantity: Quantity(dec(qty)),
        }],
        sequence: seq,
        source_venue: Some(venue),
        timestamps: ts_meta(ts_us),
        provider_identity: None,
        is_synthetic,
    })
}

fn upd(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq: u64,
    bbo_qty: (&str, &str, &str),
    is_synthetic: bool,
) -> MarketEvent {
    let (bid, ask, qty) = bbo_qty;
    MarketEvent::Update(BookUpdate {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(dec(bid)),
            quantity: Quantity(dec(qty)),
        }],
        asks: vec![BookLevel {
            price: Price(dec(ask)),
            quantity: Quantity(dec(qty)),
        }],
        first_sequence: Some(seq),
        sequence: seq,
        is_snapshot: false,
        source_venue: Some(venue),
        timestamps: ts_meta(ts_us),
        is_synthetic,
    })
}

fn trd(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    price: &str,
    qty: &str,
    side: Side,
    id: &str,
) -> MarketEvent {
    MarketEvent::Trade(Trade {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        price: Price(dec(price)),
        quantity: Quantity(dec(qty)),
        side,
        trade_id: id.to_string(),
        source_venue: Some(venue),
        timestamps: ts_meta(ts_us),
        aggregate: None,
    })
}

fn frame(stream: &str, ts_us: Timestamp, events: Vec<MarketEvent>) -> ReplayTapeFrame {
    ReplayTapeFrame {
        stream: stream.into(),
        recv_ts_us: ts_us,
        replay_ts_us: ts_us,
        events,
    }
}

fn limit_intent(
    venue: VenueId,
    symbol: &str,
    side: Side,
    price: &str,
    qty: &str,
    tif: TimeInForce,
    strategy_id: &str,
) -> OrderIntent {
    OrderIntent::crypto_spot(
        OrderIntentSpec {
            symbol: Symbol::new(symbol),
            side,
            quantity: Quantity(dec(qty)),
            order_type: OrderType::Limit,
            price: Some(Price(dec(price))),
            time_in_force: tif,
            strategy_id: strategy_id.to_string(),
        },
        Some(venue),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Obs {
    Md(Timestamp, String),
    PacketEnd(Timestamp),
    New(Timestamp, Option<Decimal>),
    Ack(Timestamp, String),
    Reject(Timestamp, String),
    Fill(Timestamp, String, Decimal, Decimal),
    Cancel(Timestamp, String),
    Completed(Timestamp, String),
}

type MdHandler = Box<dyn FnMut(&MarketEvent, &mut Vec<OrderId>) -> Vec<OrderIntent> + Send>;
type ExecHandler = Box<dyn FnMut(&ExecutionEvent, &mut Vec<OrderId>) + Send>;

struct ScriptedStrategy {
    name: &'static str,
    on_md: Mutex<MdHandler>,
    on_exec: Mutex<ExecHandler>,
    cancels: Vec<OrderId>,
    log: Arc<Mutex<Vec<Obs>>>,
}

impl ScriptedStrategy {
    fn new(
        name: &'static str,
        log: Arc<Mutex<Vec<Obs>>>,
        on_md: impl FnMut(&MarketEvent, &mut Vec<OrderId>) -> Vec<OrderIntent> + Send + 'static,
        on_exec: impl FnMut(&ExecutionEvent, &mut Vec<OrderId>) + Send + 'static,
    ) -> Self {
        Self {
            name,
            on_md: Mutex::new(Box::new(on_md)),
            on_exec: Mutex::new(Box::new(on_exec)),
            cancels: Vec::new(),
            log,
        }
    }
}

impl Strategy for ScriptedStrategy {
    fn name(&self) -> &str {
        self.name
    }

    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut self.cancels)
    }

    fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let ts = event.ordering_timestamp_us().unwrap_or(0);
        let tag = match event {
            MarketEvent::Snapshot(s) => format!("snap:{}", s.sequence),
            MarketEvent::Update(u) => format!("upd:{}", u.sequence),
            MarketEvent::Trade(t) => format!("trd:{}", t.trade_id),
            MarketEvent::Disconnect { reason, .. } => format!("disc:{reason}"),
            _ => "other".into(),
        };
        self.log.lock().expect("lock").push(Obs::Md(ts, tag));
        (self.on_md.lock().expect("lock"))(event, &mut self.cancels)
    }

    fn on_packet_end(&mut self, packet_ts_us: Timestamp) {
        self.log
            .lock()
            .expect("lock")
            .push(Obs::PacketEnd(packet_ts_us));
    }

    fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        _: &dyn LedgerReadView,
    ) {
        let obs = match event {
            ExecutionEvent::OrderNew {
                timestamp,
                arrival_price,
                ..
            } => Some(Obs::New(*timestamp, arrival_price.map(|p| p.0))),
            ExecutionEvent::OrderAck {
                order_id,
                timestamp,
            } => Some(Obs::Ack(*timestamp, order_id.0.clone())),
            ExecutionEvent::OrderReject {
                timestamp, reason, ..
            } => Some(Obs::Reject(*timestamp, reason.clone())),
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp,
                ..
            } => Some(Obs::Fill(
                *timestamp,
                order_id.0.clone(),
                price.0,
                quantity.0,
            )),
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
            } => Some(Obs::Cancel(*timestamp, order_id.0.clone())),
            ExecutionEvent::OrderCompleted {
                order_id,
                timestamp,
                ..
            } => Some(Obs::Completed(*timestamp, order_id.0.clone())),
            _ => None,
        };
        if let Some(o) = obs {
            self.log.lock().expect("lock").push(o);
        }
        (self.on_exec.lock().expect("lock"))(event, &mut self.cancels);
    }

    fn initialize(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }

    fn shutdown(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }
}

#[test]
fn p0_1_negative_fill_delta_zero_lookahead_and_non_inflated_latencies() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // 1A: OrderNew.arrival_price at t0 MUST read Frame 0 (100/101), never peeked Frame 1 (200/201).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 10_000,
                vec![upd(venue, sym, t0 + 10_000, 2, ("200", "201", "10"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1a",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::GTC,
                        "probe_1a",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(cfg, "1a".into(), &frames, TapeLoadStats::default(), strat)
            .expect("1a succeeds");
        let events = log.lock().expect("lock");
        assert!(
            events.contains(&Obs::New(t0, Some(dec("101")))),
            "arrival_price at t0 must be 101 from Frame 0, got {events:?}"
        );
    }

    // 1B-IOC: IOC eligible at t0+20ms MUST fill against Frame 0 (101), never future Frame 1 (t0+35ms: 200/201).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 35_000,
                vec![upd(venue, sym, t0 + 35_000, 2, ("200", "201", "10"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 20,
            cancel_delay_ms: 20,
            modify_delay_ms: Some(20),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1b_ioc",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "250",
                        "1",
                        TimeInForce::IOC,
                        "probe_1b_ioc",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(
            cfg,
            "1b_ioc".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("1b_ioc succeeds");
        let events = log.lock().expect("lock");
        assert!(
            events.iter().any(|e| matches!(
                e,
                Obs::Fill(ts, _, px, qty) if *ts == t0 + 20_000 && *px == dec("101") && *qty == dec("1")
            )),
            "IOC must fill at Frame 0 ask=101 at +20ms, got {events:?}"
        );
        let completed_count = events
            .iter()
            .filter(|e| matches!(e, Obs::Completed(_, _)))
            .count();
        assert_eq!(
            completed_count, 1,
            "OrderCompleted must fire exactly once: {events:?}"
        );
    }

    // 1B-PostOnly: PostOnly Buy@100 eligible at t0+20ms MUST accept against Frame 0 (100/101),
    // never falsely reject against future Frame 1 (t0+35ms: 98/99).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 35_000,
                vec![upd(venue, sym, t0 + 35_000, 2, ("98", "99", "10"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 20,
            cancel_delay_ms: 20,
            modify_delay_ms: Some(20),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            post_only_reject_on_cross: true,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1b_po",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::PostOnly,
                        "probe_1b_po",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(
            cfg,
            "1b_po".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("1b_po succeeds");
        let events = log.lock().expect("lock");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Obs::Ack(ts, _) if *ts == t0 + 20_000)),
            "PostOnly Buy@100 must be accepted at +20ms, got {events:?}"
        );
        assert!(
            events.iter().all(|e| !matches!(e, Obs::Reject(_, _))),
            "PostOnly Buy@100 must NOT reject against future Frame 1: {events:?}"
        );
    }

    // Burst non-leak: 3 future trades at t0+10ms MUST NOT leak into SymbolBurstState at t0.
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 10_000,
                vec![
                    trd(venue, sym, t0 + 10_000, "100.5", "1", Side::Buy, "b1"),
                    trd(venue, sym, t0 + 10_000, "100.5", "1", Side::Buy, "b2"),
                    trd(venue, sym, t0 + 10_000, "100.5", "1", Side::Buy, "b3"),
                ],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: -20,
            burst_trade_rate_per_sec: 3,
            burst_extra_delay_ms: 100,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_burst",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::GTC,
                        "probe_burst",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(
            cfg,
            "burst".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("burst succeeds");
        let events = log.lock().expect("lock");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Obs::Ack(ts, _) if *ts == t0 + 25_000)),
            "OrderAck must land at exact +25ms (zero burst leak from +10ms trades), got {events:?}"
        );
    }

    // 1C: Non-inflated submit (submit=25, D=20, resp=5 -> eligible +25ms, trade at +30ms MUST fill).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 30_000,
                vec![trd(venue, sym, t0 + 30_000, "99.5", "5", Side::Sell, "t1c")],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1c",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::GTC,
                        "probe_1c",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        let summary =
            ReplayDriver::run_frames(cfg, "1c".into(), &frames, TapeLoadStats::default(), strat)
                .expect("1c succeeds");
        assert_eq!(
            summary.fill_count, 1,
            "trade 5ms after eligible_at MUST fill"
        );
        let events = log.lock().expect("lock");
        let ack_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Ack(_, _)))
            .expect("OrderAck");
        let fill_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Fill(_, _, _, _)))
            .expect("Fill");
        assert!(ack_idx < fill_idx, "OrderAck must precede Fill: {events:?}");
    }

    // 1D: Non-inflated cancel (cancel=25, D=20, resp=5 -> cancel sent +70ms, effective +95ms,
    // trade at +105ms MUST NOT fill).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 70_000,
                vec![upd(venue, sym, t0 + 70_000, 2, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 105_000,
                vec![trd(
                    venue,
                    sym,
                    t0 + 105_000,
                    "99.5",
                    "5",
                    Side::Sell,
                    "t1d",
                )],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tracked_id: Arc<Mutex<Option<OrderId>>> = Arc::new(Mutex::new(None));
        let tracked_exec = Arc::clone(&tracked_id);
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1d",
            Arc::clone(&log),
            move |ev, cancels| match ev {
                MarketEvent::Snapshot(_) => vec![limit_intent(
                    venue,
                    sym,
                    Side::Buy,
                    "100",
                    "1",
                    TimeInForce::GTC,
                    "probe_1d",
                )],
                MarketEvent::Update(_) => {
                    if let Some(id) = tracked_id.lock().expect("lock").clone() {
                        cancels.push(id);
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            },
            move |ev, _| {
                if let ExecutionEvent::OrderAck { order_id, .. } = ev {
                    *tracked_exec.lock().expect("lock") = Some(order_id.clone());
                }
            },
        ));
        let summary =
            ReplayDriver::run_frames(cfg, "1d".into(), &frames, TapeLoadStats::default(), strat)
                .expect("1d succeeds");
        assert_eq!(
            summary.fill_count, 0,
            "cancel at +95ms must beat trade at +105ms"
        );
        assert_eq!(summary.cancel_count, 1);
    }

    // 1H: Early Fill callback on Order A at +85ms cancels Order C (effective +110ms) before Trade 2 (+120ms).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 100_000,
                vec![trd(
                    venue,
                    sym,
                    t0 + 100_000,
                    "99.5",
                    "5",
                    Side::Sell,
                    "t1h_a",
                )],
            ),
            frame(
                "bybit_trades",
                t0 + 120_000,
                vec![trd(
                    venue,
                    sym,
                    t0 + 120_000,
                    "98.5",
                    "5",
                    Side::Sell,
                    "t1h_c",
                )],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let order_c_id: Arc<Mutex<Option<OrderId>>> = Arc::new(Mutex::new(None));
        let order_c_exec = Arc::clone(&order_c_id);
        let mut ack_seen = 0_u32;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1h",
            Arc::clone(&log),
            move |ev, _| {
                if matches!(ev, MarketEvent::Snapshot(_)) {
                    return vec![
                        limit_intent(
                            venue,
                            sym,
                            Side::Buy,
                            "100",
                            "1",
                            TimeInForce::GTC,
                            "probe_1h",
                        ),
                        limit_intent(
                            venue,
                            sym,
                            Side::Buy,
                            "99",
                            "1",
                            TimeInForce::GTC,
                            "probe_1h",
                        ),
                    ];
                }
                Vec::new()
            },
            move |ev, cancels| match ev {
                ExecutionEvent::OrderAck { order_id, .. } => {
                    ack_seen += 1;
                    if ack_seen == 2 {
                        *order_c_exec.lock().expect("lock") = Some(order_id.clone());
                    }
                }
                ExecutionEvent::Fill { timestamp, .. } if *timestamp == t0 + 85_000 => {
                    if let Some(cid) = order_c_exec.lock().expect("lock").clone() {
                        cancels.push(cid);
                    }
                }
                _ => {}
            },
        ));
        let summary =
            ReplayDriver::run_frames(cfg, "1h".into(), &frames, TapeLoadStats::default(), strat)
                .expect("1h succeeds");
        assert_eq!(summary.order_count, 2);
        assert_eq!(
            summary.fill_count, 1,
            "early Fill callback cancel on Order C must beat Trade 2 at +120ms"
        );
        assert_eq!(summary.cancel_count, 1);
    }

    // 1F: Non-inflated modify (modify=25, D=20, resp=5 -> modify sent +50ms, effective +75ms,
    // OrderModified visible at +80ms, crossing trade at +80ms matches modified price 100.5).
    {
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 25,
            cancel_delay_ms: 25,
            modify_delay_ms: Some(25),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: -20,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let mut vsim = SimulatedExecutionClient::try_new_virtual(venue, sim_cfg).expect("vsim");
        vsim.on_market_event_virtual(&snap(venue, sym, t0, 1, ("100", "101", "10"), false), t0)
            .expect("seed");
        let mut env = OrderIntentEnvelope::new(
            limit_intent(venue, sym, Side::Buy, "98", "1", TimeInForce::GTC, "1f"),
            Default::default(),
        );
        env.account_id = Some(AccountId("replay_sim".into()));
        let oid = vsim.place_order_virtual(&env, t0).expect("place");
        vsim.advance_virtual_deadlines_up_to(t0 + 25_000)
            .expect("activate");
        vsim.modify_order_virtual(&oid, None, Some(Price(dec("100.5"))), t0 + 50_000)
            .expect("modify at +50ms");
        vsim.advance_virtual_deadlines_up_to(t0 + 75_000)
            .expect("modify effective at +75ms (not +95ms)");
        vsim.on_market_event_virtual(
            &trd(venue, sym, t0 + 80_000, "100.0", "5", Side::Sell, "t1f"),
            t0 + 80_000,
        )
        .expect("trade at +80ms");
        let all = vsim.drain_due_events(t0 + 200_000);
        assert!(
            all.iter().any(|e| matches!(
                e,
                ExecutionEvent::OrderModified { timestamp, new_price: Some(px), .. }
                    if *timestamp == t0 + 80_000 && px.0 == dec("100.5")
            )),
            "OrderModified must land at +80ms (+25ms modify + 5ms resp), got {all:?}"
        );
        assert!(
            all.iter().any(|e| matches!(
                e,
                ExecutionEvent::Fill { price, .. } if price.0 == dec("100.5")
            )),
            "trade at +80ms must fill against modified price 100.5, got {all:?}"
        );
    }
}

#[test]
fn p1_1_same_timestamp_adjacent_frames_strict_1_to_1_ordering() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // 1G-A: Update(seq=2) and Trade(99) share exact t0+10ms -> Update + PacketEnd MUST precede Fill + Trade.
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 10_000,
                vec![upd(venue, sym, t0 + 10_000, 2, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 10_000,
                vec![trd(
                    venue,
                    sym,
                    t0 + 10_000,
                    "99",
                    "5",
                    Side::Sell,
                    "t_same_ts",
                )],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1g_a",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::GTC,
                        "probe_1g_a",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(cfg, "1g_a".into(), &frames, TapeLoadStats::default(), strat)
            .expect("1g_a succeeds");
        let events = log.lock().expect("lock");
        let upd_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Md(ts, tag) if *ts == t0 + 10_000 && tag == "upd:2"))
            .expect("upd:2");
        let upd_pkt_end_idx = events
            .iter()
            .enumerate()
            .find_map(|(i, e)| {
                (i > upd_idx && matches!(e, Obs::PacketEnd(ts) if *ts == t0 + 10_000)).then_some(i)
            })
            .expect("PacketEnd after upd:2");
        let fill_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Fill(ts, _, _, _) if *ts == t0 + 10_000))
            .expect("Fill from Frame 2");
        assert!(
            upd_pkt_end_idx < fill_idx,
            "Frame 1 upd:2 + PacketEnd must strictly precede Frame 2 Fill: {events:?}"
        );
    }

    // 1G-B: Same-ms adjacent books (Frame 0: 100/101, Frame 1: 150/151) MUST NOT leak 151 into Frame 0 OrderNew.
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_ob200",
                t0,
                vec![upd(venue, sym, t0, 2, ("150", "151", "10"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 2,
            fill_delta_vs_md_ms: 0,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1g_b",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100",
                        "1",
                        TimeInForce::GTC,
                        "probe_1g_b",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(cfg, "1g_b".into(), &frames, TapeLoadStats::default(), strat)
            .expect("1g_b succeeds");
        let events = log.lock().expect("lock");
        let new_idx = events
            .iter()
            .position(|e| matches!(e, Obs::New(ts, Some(px)) if *ts == t0 && *px == dec("101")))
            .unwrap_or_else(|| panic!("expected OrderNew(arr=101) at t0, got {events:?}"));
        let upd_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Md(ts, tag) if *ts == t0 && tag == "upd:2"))
            .expect("upd:2");
        assert!(
            new_idx < upd_idx,
            "OrderNew from Frame 0 must observe Frame 0 BBO (101) before Frame 1 upd:2: {events:?}"
        );
    }
}

#[test]
fn p1_2_displayed_book_no_double_spend_on_synthetic_slot() {
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = Symbol::new("SOLUSDT");

    // Part A: WallClock DisplayedBook MUST NOT double-spend cached fresh BookBudget on synthetic slot.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    rt.block_on(async {
        let now_us = now_micros();
        let mut real_topn = TopNSnapshot::new(symbol.clone(), 5);
        if let MarketEvent::Snapshot(s) =
            snap(venue, "SOLUSDT", now_us, 1, ("100", "101", "1"), false)
        {
            real_topn.update_from_snapshot(&s);
        }
        real_topn.generation = 1;

        let mut view = MarketView {
            orderbooks: Default::default(),
            arbitrage_opportunities: Vec::new(),
            timestamp: now_us,
            version: 1,
        };
        view.orderbooks
            .insert(VenueSymbol::new(venue, symbol.clone()), Arc::new(real_topn));
        let publisher = Arc::new(snapshot::ArcSwapPublisher::new(view));

        let mut wsim = SimulatedExecutionClient::new(venue);
        wsim.bind_market_reader(publisher.clone());
        wsim.connect().await.expect("connect");

        // Place a non-crossing resting Buy@99 first so books[SOLUSDT] observes real qty=1 immediately,
        // and place two Buy@101 qty=1 IOC orders while real book is still live in MarketView.
        wsim.place_order(limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "99",
            "1",
            TimeInForce::GTC,
            "p1_2_wc",
        ))
        .await
        .expect("seed observer");
        wsim.place_order(limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_2_wc",
        ))
        .await
        .expect("buy 1");
        wsim.place_order(limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_2_wc",
        ))
        .await
        .expect("buy 2");

        // Wait briefly so match task observes real qty=1 on the first tick, then swap to synthetic slot
        // before the 40ms fill_delay expires on both Buy@101 orders.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        let mut synth_topn = TopNSnapshot::new(symbol.clone(), 5);
        if let MarketEvent::Snapshot(s) = snap(
            venue,
            "SOLUSDT",
            now_us + 20_000,
            2,
            ("100", "101", "1"),
            true,
        ) {
            synth_topn.update_from_snapshot(&s);
        }
        synth_topn.generation = 2;
        let mut synth_view = MarketView {
            orderbooks: Default::default(),
            arbitrage_opportunities: Vec::new(),
            timestamp: now_us + 20_000,
            version: 2,
        };
        synth_view.orderbooks.insert(
            VenueSymbol::new(venue, symbol.clone()),
            Arc::new(synth_topn),
        );
        publisher.store(Arc::new(synth_view));

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(
            wsim.simulated_position(&symbol).await,
            dec("1"),
            "WallClock must consume real qty=1 once (never double-spend to 2 on synthetic slot)"
        );
    });

    // Part B: VirtualEventTime DisplayedBook MUST NOT double-spend when observed == false.
    let t0: Timestamp = 1_796_429_100_000_000;
    let vsim_cfg = SimulatedExecutionConfig {
        clock_mode: ClockMode::VirtualEventTime,
        submit_latency_ms: 0,
        response_latency_ms: 0,
        ..Default::default()
    };
    let mut vsim = SimulatedExecutionClient::try_new_virtual(venue, vsim_cfg).expect("vsim");
    vsim.on_market_event_virtual(
        &snap(venue, "SOLUSDT", t0, 10, ("100", "101", "1"), false),
        t0,
    )
    .expect("seed real book seq=10 qty=1");
    // Feed synthetic snapshot (ignored) and stale-seq book so observed == false while budget is fresh.
    vsim.on_market_event_virtual(
        &snap(venue, "SOLUSDT", t0 + 1_000, 11, ("100", "101", "1"), true),
        t0 + 1_000,
    )
    .expect("ignore synthetic");

    let mut env1 = OrderIntentEnvelope::new(
        limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_2_v",
        ),
        Default::default(),
    );
    env1.account_id = Some(AccountId("replay_sim".into()));
    vsim.place_order_virtual(&env1, t0 + 2_000)
        .expect("order 1");

    let mut env2 = OrderIntentEnvelope::new(
        limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_2_v",
        ),
        Default::default(),
    );
    env2.account_id = Some(AccountId("replay_sim".into()));
    vsim.place_order_virtual(&env2, t0 + 3_000)
        .expect("order 2");

    let events = vsim.drain_due_events(t0 + 10_000);
    let fill_qty: Decimal = events
        .iter()
        .filter_map(|e| match e {
            ExecutionEvent::Fill { quantity, .. } => Some(quantity.0),
            _ => None,
        })
        .sum();
    assert_eq!(
        fill_qty,
        dec("1"),
        "Virtual DisplayedBook must fill qty=1 total: {events:?}"
    );
    assert_eq!(vsim.simulated_position_virtual(&symbol), dec("1"));
}

#[test]
fn p1_3_virtual_displayed_book_enforces_staleness_cutoff() {
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = Symbol::new("SOLUSDT");
    let t0: Timestamp = 1_796_429_100_000_000;
    let t_one_hour_later = t0 + 3_600_000_000;

    let vsim_cfg = SimulatedExecutionConfig {
        clock_mode: ClockMode::VirtualEventTime,
        submit_latency_ms: 0,
        response_latency_ms: 0,
        ..Default::default()
    };
    let mut vsim = SimulatedExecutionClient::try_new_virtual(venue, vsim_cfg).expect("vsim");
    vsim.on_market_event_virtual(
        &snap(venue, "SOLUSDT", t0, 1, ("100", "101", "10"), false),
        t0,
    )
    .expect("seed book at t0");

    // 1 hour later with zero book updates: DisplayedBook MUST reject stale fill.
    let mut stale_env = OrderIntentEnvelope::new(
        limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_3",
        ),
        Default::default(),
    );
    stale_env.account_id = Some(AccountId("replay_sim".into()));
    vsim.place_order_virtual(&stale_env, t_one_hour_later)
        .expect("submit stale IOC");
    let stale_events = vsim.drain_due_events(t_one_hour_later);
    assert!(
        stale_events
            .iter()
            .all(|e| !matches!(e, ExecutionEvent::Fill { .. })),
        "1h-stale DisplayedBook must produce 0 fills, got {stale_events:?}"
    );
    assert!(
        stale_events
            .iter()
            .any(|e| matches!(e, ExecutionEvent::OrderCanceled { .. })),
        "1h-stale IOC must cancel cleanly, got {stale_events:?}"
    );
    assert_eq!(vsim.simulated_position_virtual(&symbol), Decimal::ZERO);

    // Fresh real update restores matching immediately.
    let t_fresh = t_one_hour_later + 1_000;
    vsim.on_market_event_virtual(
        &upd(venue, "SOLUSDT", t_fresh, 2, ("100", "101", "10"), false),
        t_fresh,
    )
    .expect("fresh update");
    let mut fresh_env = OrderIntentEnvelope::new(
        limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            "101",
            "1",
            TimeInForce::IOC,
            "p1_3",
        ),
        Default::default(),
    );
    fresh_env.account_id = Some(AccountId("replay_sim".into()));
    vsim.place_order_virtual(&fresh_env, t_fresh)
        .expect("submit fresh IOC");
    let fresh_events = vsim.drain_due_events(t_fresh);
    assert!(
        fresh_events
            .iter()
            .any(|e| matches!(e, ExecutionEvent::Fill { quantity, .. } if quantity.0 == dec("1"))),
        "fresh book must fill IOC, got {fresh_events:?}"
    );
}

#[test]
fn p1_4_positive_fill_delta_never_cancels_before_fill() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // Part A: DisplayedBook partial-fill IOC with fill_delta=+50ms, response=10ms, submit=5ms.
    // Fill lands at +65ms; remainder OrderCanceled MUST arrive at +65ms AFTER Fill (never +15ms).
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "1"), false)],
            ),
            frame(
                "bybit_ob200",
                t0 + 200_000,
                vec![upd(venue, sym, t0 + 200_000, 2, ("100", "101", "1"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            submit_latency_ms: 5,
            cancel_latency_ms: 5,
            modify_latency_ms: 5,
            response_latency_ms: 10,
            fill_delta_vs_md_ms: 50,
            trade_through: None,
        };
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1e_ioc",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "101",
                        "2",
                        TimeInForce::IOC,
                        "probe_1e_ioc",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        let summary = ReplayDriver::run_frames(
            cfg,
            "1e_ioc".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("positive fill_delta IOC must not halt AccountLedger");
        assert_eq!(summary.fill_count, 1);
        assert_eq!(summary.cancel_count, 1);
        let events = log.lock().expect("lock");
        let fill_idx = events
            .iter()
            .position(
                |e| matches!(e, Obs::Fill(ts, _, _, qty) if *ts == t0 + 65_000 && *qty == dec("1")),
            )
            .unwrap_or_else(|| panic!("expected Fill(1) at +65ms, got {events:?}"));
        let cxl_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Cancel(ts, _) if *ts == t0 + 65_000))
            .unwrap_or_else(|| panic!("expected Cancel at +65ms, got {events:?}"));
        assert!(
            fill_idx < cxl_idx,
            "Fill must strictly precede OrderCanceled: {events:?}"
        );
    }

    // Part B: FifoPartial resting-order partial fill + cancel race under positive fill_delta=+50ms.
    {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 20_000,
                vec![trd(venue, sym, t0 + 20_000, "99.5", "1", Side::Sell, "pf1")],
            ),
            frame(
                "bybit_ob200",
                t0 + 30_000,
                vec![upd(venue, sym, t0 + 30_000, 2, ("100", "101", "10"), false)],
            ),
        ];
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: 50,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::FifoPartial {
                queue_ahead_usd: Decimal::ZERO,
            },
            ..Default::default()
        });
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tracked: Arc<Mutex<Option<OrderId>>> = Arc::new(Mutex::new(None));
        let tracked_exec = Arc::clone(&tracked);
        let strat = Box::new(ScriptedStrategy::new(
            "probe_1e_race",
            Arc::clone(&log),
            move |ev, cancels| match ev {
                MarketEvent::Snapshot(_) => vec![limit_intent(
                    venue,
                    sym,
                    Side::Buy,
                    "100",
                    "2",
                    TimeInForce::GTC,
                    "probe_1e_race",
                )],
                MarketEvent::Update(_) => {
                    if let Some(id) = tracked.lock().expect("lock").clone() {
                        cancels.push(id);
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            },
            move |ev, _| {
                if let ExecutionEvent::OrderAck { order_id, .. } = ev {
                    *tracked_exec.lock().expect("lock") = Some(order_id.clone());
                }
            },
        ));
        let summary = ReplayDriver::run_frames(
            cfg,
            "1e_race".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("positive fill_delta partial+cancel race must succeed");
        assert_eq!(summary.fill_count, 1);
        assert_eq!(summary.cancel_count, 1);
        let events = log.lock().expect("lock");
        let fill_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Fill(ts, _, _, _) if *ts == t0 + 75_000))
            .unwrap_or_else(|| panic!("expected partial Fill at +75ms, got {events:?}"));
        let cxl_idx = events
            .iter()
            .position(|e| matches!(e, Obs::Cancel(ts, _) if *ts == t0 + 75_000))
            .unwrap_or_else(|| panic!("expected clamped Cancel at +75ms, got {events:?}"));
        assert!(
            fill_idx < cxl_idx,
            "partial Fill must strictly precede clamped OrderCanceled: {events:?}"
        );
    }
}

#[test]
fn p2_1_exact_bybit_gap_and_binance_crossed_frame_counts() {
    // 1. Bybit 1-gap tape (u=100 snap -> u=101 delta -> u=105 delta): gapped_frames == 1, crossed_frames == 0.
    let bybit_ndjson = concat!(
        r#"{"stream":"bybit_ob200","event":{"r":1796429100000,"d":{"topic":"orderbook.200.SOLUSDT","type":"snapshot","ts":1796429100000,"cts":1796429100000,"data":{"s":"SOLUSDT","b":[["100.0","10.0"]],"a":[["101.0","10.0"]],"u":100,"seq":100}}}}"#,
        "\n",
        r#"{"stream":"bybit_ob200","event":{"r":1796429100010,"d":{"topic":"orderbook.200.SOLUSDT","type":"delta","ts":1796429100010,"cts":1796429100010,"data":{"s":"SOLUSDT","b":[["100.0","11.0"]],"a":[],"u":101,"seq":101}}}}"#,
        "\n",
        r#"{"stream":"bybit_ob200","event":{"r":1796429100020,"d":{"topic":"orderbook.200.SOLUSDT","type":"delta","ts":1796429100020,"cts":1796429100020,"data":{"s":"SOLUSDT","b":[["100.0","12.0"]],"a":[],"u":105,"seq":105}}}}"#,
        "\n"
    );
    let bybit_cfg = ReplayConfig::new(VenueId::BYBIT_LINEAR, ReplayClockSource::Receive);
    let noop_bybit = Box::new(ScriptedStrategy::new(
        "noop_bybit",
        Arc::new(Mutex::new(Vec::new())),
        |_, _| Vec::new(),
        |_, _| {},
    ));
    let bybit_summary =
        ReplayDriver::run_tape_bytes(bybit_cfg, bybit_ndjson.as_bytes(), noop_bybit)
            .expect("bybit gap replay");
    assert_eq!(bybit_summary.frame_count, 3);
    assert_eq!(
        bybit_summary.gapped_frames, 1,
        "1 Bybit sequence gap must count as exactly 1 (never double-counted)"
    );
    assert_eq!(bybit_summary.crossed_frames, 0);

    // 2. Binance 1-crossed @depth20@100ms frame (bid=102 > ask=101): crossed_frames == 1, gapped_frames == 0.
    let binance_ndjson = concat!(
        r#"{"stream":"binance_depth20","event":{"r":1796429100000,"d":{"stream":"solusdt@depth20@100ms","data":{"e":"depthUpdate","E":1796429100000,"T":1796429100000,"s":"SOLUSDT","U":1,"u":1,"pu":0,"b":[["100.00","10.0"]],"a":[["101.00","10.0"]]}}}}"#,
        "\n",
        r#"{"stream":"binance_depth20","event":{"r":1796429100100,"d":{"stream":"solusdt@depth20@100ms","data":{"e":"depthUpdate","E":1796429100100,"T":1796429100100,"s":"SOLUSDT","U":2,"u":2,"pu":1,"b":[["102.00","10.0"]],"a":[["101.00","10.0"]]}}}}"#,
        "\n"
    );
    let binance_cfg = ReplayConfig::new(VenueId::BINANCE_FUTURES, ReplayClockSource::Receive);
    let noop_binance = Box::new(ScriptedStrategy::new(
        "noop_binance",
        Arc::new(Mutex::new(Vec::new())),
        |_, _| Vec::new(),
        |_, _| {},
    ));
    let binance_summary =
        ReplayDriver::run_tape_bytes(binance_cfg, binance_ndjson.as_bytes(), noop_binance)
            .expect("binance crossed replay");
    assert_eq!(binance_summary.frame_count, 2);
    assert_eq!(
        binance_summary.crossed_frames, 1,
        "1 Binance crossed @depth20 frame must count as crossed_frames == 1"
    );
    assert_eq!(
        binance_summary.gapped_frames, 0,
        "crossed @depth20 must NOT be misclassified into gapped_frames"
    );
}

#[test]
fn p2_2_wallclock_builder_and_p2_3_single_order_completed_and_p2_5_deterministic_init() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // P2-2: Infallible with_trade_through_paper stays strictly WallClock and refuses invalid virtual state.
    let invalid_tt = TradeThroughPaperConfig {
        clock_mode: ClockMode::VirtualEventTime,
        replay_clock: ReplayClockSource::Venue,
        fill_delta_vs_md_ms: -50,
        fill_delay_ms: 5,
        ..Default::default()
    };
    let wc = SimulatedExecutionClient::with_trade_through_paper(venue, invalid_tt.clone());
    assert_eq!(wc.clock_mode(), ClockMode::WallClock);
    assert!(wc.virtual_config().is_none());
    assert!(SimulatedExecutionClient::try_with_trade_through_virtual(venue, invalid_tt).is_err());

    // P2-3: Full fill delivers ExecutionEvent::OrderCompleted EXACTLY ONCE in both TradeThrough and DisplayedBook.
    for use_trade_through in [true, false] {
        let frames = vec![
            frame(
                "bybit_ob200",
                t0,
                vec![snap(venue, sym, t0, 1, ("100", "101", "10"), false)],
            ),
            frame(
                "bybit_trades",
                t0 + 20_000,
                vec![trd(
                    venue,
                    sym,
                    t0 + 20_000,
                    "99.5",
                    "10",
                    Side::Sell,
                    "t_done",
                )],
            ),
        ];
        let sim_cfg = if use_trade_through {
            SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
                fill_delay_ms: 5,
                cancel_delay_ms: 5,
                modify_delay_ms: Some(5),
                response_latency_ms: 2,
                fill_delta_vs_md_ms: 0,
                clock_mode: ClockMode::VirtualEventTime,
                replay_clock: ReplayClockSource::Receive,
                fill_model: TradeThroughFillModel::Binary,
                ..Default::default()
            })
        } else {
            SimulatedExecutionConfig {
                clock_mode: ClockMode::VirtualEventTime,
                replay_clock: ReplayClockSource::Receive,
                submit_latency_ms: 5,
                cancel_latency_ms: 5,
                modify_latency_ms: 5,
                response_latency_ms: 2,
                fill_delta_vs_md_ms: 0,
                trade_through: None,
            }
        };
        let cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "probe_p2_3",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    let (px, tif) = if use_trade_through {
                        ("100", TimeInForce::GTC)
                    } else {
                        ("101", TimeInForce::IOC)
                    };
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        px,
                        "1",
                        tif,
                        "probe_p2_3",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        let summary =
            ReplayDriver::run_frames(cfg, "p2_3".into(), &frames, TapeLoadStats::default(), strat)
                .expect("p2_3 replay");
        assert_eq!(summary.fill_count, 1);
        let events = log.lock().expect("lock");
        let completed_count = events
            .iter()
            .filter(|e| matches!(e, Obs::Completed(_, _)))
            .count();
        assert_eq!(
            completed_count, 1,
            "OrderCompleted must fire exactly once (use_trade_through={use_trade_through}): {events:?}"
        );
    }

    // P2-5: Deterministic Engine + LatencyMonitor anchor at explicit start_time_us without wall-clock init.
    let _engine = Engine::new_deterministic(EngineConfig::default(), t0);
    let monitor = LatencyMonitor::new_at(LatencyMonitorConfig::default(), t0);
    assert!(monitor.get_all_stats().is_empty());
}

#[test]
fn deterministic_replay_observes_matured_fill_markouts_bps_bit_exact() {
    let venue = VenueId::BYBIT;
    let sym = "BTCUSDT";
    let t0 = 1_765_000_000_000_000_u64;

    let frames = vec![
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0,
            replay_ts_us: t0,
            events: vec![snap(venue, sym, t0, 1, ("99.95", "100.05", "10"), false)],
        },
        ReplayTapeFrame {
            stream: "publicTrade.BTCUSDT".to_string(),
            recv_ts_us: t0 + 10_000,
            replay_ts_us: t0 + 10_000,
            events: vec![trd(venue, sym, t0 + 10_000, "99.90", "2", Side::Sell, "t1")],
        },
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0 + 1_100_000,
            replay_ts_us: t0 + 1_100_000,
            events: vec![snap(
                venue,
                sym,
                t0 + 1_100_000,
                2,
                ("100.05", "100.15", "10"),
                false,
            )],
        },
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0 + 2_100_000,
            replay_ts_us: t0 + 2_100_000,
            events: vec![snap(
                venue,
                sym,
                t0 + 2_100_000,
                3,
                ("100.15", "100.25", "10"),
                false,
            )],
        },
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0 + 4_100_000,
            replay_ts_us: t0 + 4_100_000,
            events: vec![snap(
                venue,
                sym,
                t0 + 4_100_000,
                4,
                ("100.35", "100.45", "10"),
                false,
            )],
        },
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0 + 8_100_000,
            replay_ts_us: t0 + 8_100_000,
            events: vec![snap(
                venue,
                sym,
                t0 + 8_100_000,
                5,
                ("99.75", "99.85", "10"),
                false,
            )],
        },
        ReplayTapeFrame {
            stream: "orderbook.50.BTCUSDT".to_string(),
            recv_ts_us: t0 + 16_100_000,
            replay_ts_us: t0 + 16_100_000,
            events: vec![snap(
                venue,
                sym,
                t0 + 16_100_000,
                6,
                ("100.45", "100.55", "10"),
                false,
            )],
        },
    ];

    let run_once = || {
        let mut engine_cfg = EngineConfig::default();
        engine_cfg.feed_validity.silence_limit_us = u64::MAX;
        engine_cfg.feed_validity.stale_age_us = u64::MAX;
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::Binary,
            fill_delay_ms: 1,
            response_latency_ms: 1,
            maker_fee_bps: Decimal::ZERO,
            taker_fee_bps: dec("5.5"),
            ..Default::default()
        });
        let mut cfg =
            ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);
        cfg.engine_config = engine_cfg;
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sent = false;
        let strat = Box::new(ScriptedStrategy::new(
            "replay_markouts",
            Arc::clone(&log),
            move |ev, _| {
                if !sent && matches!(ev, MarketEvent::Snapshot(_)) {
                    sent = true;
                    return vec![limit_intent(
                        venue,
                        sym,
                        Side::Buy,
                        "100.0",
                        "1",
                        TimeInForce::GTC,
                        "replay_markouts",
                    )];
                }
                Vec::new()
            },
            |_, _| {},
        ));
        ReplayDriver::run_frames(
            cfg,
            "markouts_replay".into(),
            &frames,
            TapeLoadStats::default(),
            strat,
        )
        .expect("replay succeeds")
    };

    let run1 = run_once();
    let run2 = run_once();
    assert_eq!(
        run1, run2,
        "replay summary including markouts must be bit-exact"
    );
    assert_eq!(run1.fill_count, 1);
    let markouts = run1
        .fill_markouts_bps
        .expect("ReplaySummary must expose matured fill_markouts_bps");
    assert_eq!(markouts.sample_count, 1);
    assert_eq!(markouts.h0s, "0");
    assert_eq!(markouts.h1s, "10");
    assert_eq!(markouts.h2s, "20");
    assert_eq!(markouts.h4s, "40");
    assert_eq!(markouts.h8s, "-20");
    assert_eq!(markouts.h16s, "50");
}
