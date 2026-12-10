#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use adapter_binance_data::parse_binance_ws_frame_with_recv_ts;
use adapter_bybit_data::parse_bybit_ws_message_with_recv_ts;
use engine::aggregation::{MarketView, TopNSnapshot};
use flate2::read::GzDecoder;
use hft_core::{
    AccountId, BookBudget, DecimalStep, DisplayedBookLevel, DisplayedBookSnapshot,
    ExchangeEventTimestamp, InstrumentPrecision, LocalReceiveTimestamp, LotQty,
    MarketDataTimestamps, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce,
    Timestamp, VenueId, VenueSymbol,
};
use ports::{
    AccountView, BookLevel, BookUpdate, ExecutionClient, ExecutionEvent, LedgerReadView,
    MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope, OrderIntentSpec, Strategy,
    StrategyContext, Trade,
};
use runtime::replay::{load_wire_tape, ReplayConfig, ReplayDriver, ReplayTapeFrame, TapeLoadStats};
use runtime::system_builder::{
    ClockMode, ReplayClockSource, SimulatedExecutionClient, SimulatedExecutionConfig,
    TradeThroughFillModel, TradeThroughPaperConfig,
};
use rust_decimal::Decimal;
use std::io::{BufRead, BufReader};

const HOLDOUT_CUTOFF_US: Timestamp = 1_796_688_000_000_000;
const MAX_FIXTURE_BYTES: usize = 204_800;

struct FixtureSpec {
    rel_path: &'static str,
    venue: VenueId,
    symbol: &'static str,
    tick: &'static str,
    lot: &'static str,
    order_qty: &'static str,
    expected_sha256: &'static str,
    expected_size: usize,
    expected_frames: u64,
    is_bybit: bool,
}

const GOLDEN_FIXTURES: [FixtureSpec; 4] = [
    FixtureSpec {
        rel_path: "bybit_linear/bybit_calm_solusdt_20261205_0005.ndjson.gz",
        venue: VenueId::BYBIT_LINEAR,
        symbol: "SOLUSDT",
        tick: "0.01",
        lot: "0.1",
        order_qty: "0.5",
        expected_sha256: "c16b0f15c947ed3a797370e1e884181b685dbce09a5af09a12f810630329ca5c",
        expected_size: 195_677,
        expected_frames: 1_080,
        is_bybit: true,
    },
    FixtureSpec {
        rel_path: "binance_usdm/binance_calm_solusdt_20261205_0005.ndjson.gz",
        venue: VenueId::BINANCE_FUTURES,
        symbol: "SOLUSDT",
        tick: "0.01",
        lot: "0.01",
        order_qty: "0.50",
        expected_sha256: "0747ae936deacd134fe3225a040167a0737bb1ae6fd3f033095a409d6d7a624f",
        expected_size: 187_312,
        expected_frames: 11_973,
        is_bybit: false,
    },
    FixtureSpec {
        rel_path: "bybit_linear/bybit_burst_strkusdt_20261206_0204.ndjson.gz",
        venue: VenueId::BYBIT_LINEAR,
        symbol: "STRKUSDT",
        tick: "0.00001",
        lot: "0.1",
        order_qty: "100.0",
        expected_sha256: "1b07965550004ca45710b693d2b1a18ae500b53c8a089ea2f49f3a699a3a9804",
        expected_size: 157_941,
        expected_frames: 839,
        is_bybit: true,
    },
    FixtureSpec {
        rel_path: "binance_usdm/binance_burst_strkusdt_20261206_0204.ndjson.gz",
        venue: VenueId::BINANCE_FUTURES,
        symbol: "STRKUSDT",
        tick: "0.00001",
        lot: "0.1",
        order_qty: "100.0",
        expected_sha256: "6316d576aaed502f531a5678e21df5d1db9bfa4942d3eb198150754afceca7b9",
        expected_size: 195_264,
        expected_frames: 9_432,
        is_bybit: false,
    },
];

fn fixture_path(rel_path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/market_data")
        .join(rel_path)
}

fn dec(raw: &str) -> Decimal {
    Decimal::from_str(raw).expect("valid decimal literal")
}

fn precision_for(tick: &str, lot: &str) -> InstrumentPrecision {
    InstrumentPrecision::new(
        DecimalStep::from_str_exact(tick).expect("tick step"),
        DecimalStep::from_str_exact(lot).expect("lot step"),
        LotQty(1),
        None,
        Decimal::ZERO,
        None,
    )
    .expect("valid precision")
}

fn make_limit_intent(
    venue: VenueId,
    symbol: &str,
    side: Side,
    price: Price,
    qty: Decimal,
    strategy_id: &str,
) -> OrderIntent {
    OrderIntent::crypto_spot(
        OrderIntentSpec {
            symbol: Symbol::new(symbol),
            side,
            quantity: Quantity(qty),
            order_type: OrderType::Limit,
            price: Some(price),
            time_in_force: TimeInForce::GTC,
            strategy_id: strategy_id.to_string(),
        },
        Some(venue),
    )
}

/// Deterministic probe strategy that exercises passive limit fills, far-limit
/// cancels, `AccountLedger` observation, and `on_packet_end` boundaries.
struct DeterministicProbeStrategy {
    venue: VenueId,
    symbol: Symbol,
    tick: Decimal,
    qty: Decimal,
    placed_passive_count: u32,
    placed_cancel_count: u32,
    book_ticks_seen: u64,
    pending_cancellable: Vec<(OrderId, u64)>,
    cancel_queue: Vec<OrderId>,
    cancel_order_cids: Vec<String>,
    last_cid_seq: u32,
    packet_ends_observed: Arc<Mutex<u64>>,
}

impl DeterministicProbeStrategy {
    fn new(
        venue: VenueId,
        symbol: &str,
        tick: Decimal,
        qty: Decimal,
        packet_ends_observed: Arc<Mutex<u64>>,
    ) -> Self {
        Self {
            venue,
            symbol: Symbol::new(symbol),
            tick,
            qty,
            placed_passive_count: 0,
            placed_cancel_count: 0,
            book_ticks_seen: 0,
            pending_cancellable: Vec::new(),
            cancel_queue: Vec::new(),
            cancel_order_cids: Vec::new(),
            last_cid_seq: 0,
            packet_ends_observed,
        }
    }
}

impl Strategy for DeterministicProbeStrategy {
    fn name(&self) -> &str {
        "deterministic_probe"
    }

    fn drain_cancel_requests(&mut self) -> Vec<OrderId> {
        std::mem::take(&mut self.cancel_queue)
    }

    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_market_event_with_context(
        &mut self,
        _event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let Some(book) = context.book else {
            return Vec::new();
        };
        if book.is_synthetic {
            return Vec::new();
        }
        let (Some(&best_bid), Some(&best_ask)) = (book.bid_prices.first(), book.ask_prices.first())
        else {
            return Vec::new();
        };
        if best_bid.0 <= Decimal::ZERO || best_ask.0 <= best_bid.0 {
            return Vec::new();
        }

        self.book_ticks_seen = self.book_ticks_seen.saturating_add(1);

        let mut remaining = Vec::new();
        for (oid, ack_tick) in self.pending_cancellable.drain(..) {
            if self.book_ticks_seen >= ack_tick.saturating_add(2) {
                self.cancel_queue.push(oid);
            } else {
                remaining.push((oid, ack_tick));
            }
        }
        self.pending_cancellable = remaining;

        let mut out = Vec::new();
        if self.placed_passive_count < 3
            && (self.book_ticks_seen == 2
                || self.book_ticks_seen == 20
                || self.book_ticks_seen == 40)
        {
            self.placed_passive_count += 1;
            let side = if self.placed_passive_count % 2 == 1 {
                Side::Buy
            } else {
                Side::Sell
            };
            let px = match side {
                Side::Buy => best_bid,
                Side::Sell => best_ask,
            };
            out.push(make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                side,
                px,
                self.qty,
                self.name(),
            ));
        }

        if self.placed_cancel_count < 2 && (self.book_ticks_seen == 5 || self.book_ticks_seen == 30)
        {
            self.placed_cancel_count += 1;
            self.last_cid_seq += 1;
            let far_bid = (best_bid.0 - self.tick * Decimal::from(50)).max(self.tick);
            out.push(make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(far_bid),
                self.qty,
                self.name(),
            ));
            self.cancel_order_cids
                .push(format!("cxl_target_{}", self.last_cid_seq));
        }

        out
    }

    fn on_packet_end(&mut self, _packet_ts_us: Timestamp) {
        *self.packet_ends_observed.lock().expect("lock") += 1;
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
        if let ExecutionEvent::OrderAck { order_id, .. } = event {
            if let Some(order) = ledger.order_info_by_id(order_id) {
                if order.side == Side::Buy
                    && !self.cancel_order_cids.is_empty()
                    && self.pending_cancellable.len() < self.placed_cancel_count as usize
                {
                    self.cancel_order_cids.remove(0);
                    self.pending_cancellable
                        .push((order_id.clone(), self.book_ticks_seen));
                }
            }
        }
    }

    fn initialize(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }

    fn shutdown(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }
}

#[test]
fn golden_fixtures_sha256_size_and_strict_holdout_cutoff() {
    let manifest_path = fixture_path("fixtures_manifest.json");
    assert!(manifest_path.exists(), "fixtures_manifest.json must exist");

    for spec in &GOLDEN_FIXTURES {
        let path = fixture_path(spec.rel_path);
        let raw = std::fs::read(&path).expect("fixture file readable");
        assert!(
            raw.len() <= MAX_FIXTURE_BYTES,
            "{} size {} exceeds 200 KiB limit",
            spec.rel_path,
            raw.len()
        );
        assert_eq!(
            raw.len(),
            spec.expected_size,
            "exact size for {}",
            spec.rel_path
        );

        let loaded = load_wire_tape(
            &path,
            spec.venue,
            ReplayClockSource::Receive,
            Some(HOLDOUT_CUTOFF_US),
        )
        .unwrap_or_else(|err| panic!("load_wire_tape failed for {}: {err}", spec.rel_path));

        assert_eq!(
            loaded.fixture_sha256, spec.expected_sha256,
            "exact SHA-256 for {}",
            spec.rel_path
        );
        assert_eq!(
            loaded.stats.frame_count, spec.expected_frames,
            "exact frame count for {}",
            spec.rel_path
        );

        for (idx, frame) in loaded.frames.iter().enumerate() {
            assert!(
                frame.recv_ts_us < HOLDOUT_CUTOFF_US,
                "{} frame {} recv_ts {} >= cutoff",
                spec.rel_path,
                idx,
                frame.recv_ts_us
            );
            for ev in &frame.events {
                if let Some(ts) = ev.timestamps() {
                    if let Some(v) = ts.exchange_event {
                        assert!(
                            v.as_micros() < HOLDOUT_CUTOFF_US,
                            "{} frame {} exchange_event {} >= cutoff",
                            spec.rel_path,
                            idx,
                            v.as_micros()
                        );
                    }
                    if let Some(v) = ts.exchange_publish {
                        assert!(
                            v.as_micros() < HOLDOUT_CUTOFF_US,
                            "{} frame {} exchange_publish {} >= cutoff",
                            spec.rel_path,
                            idx,
                            v.as_micros()
                        );
                    }
                    if let Some(v) = ts.exchange_trade {
                        assert!(
                            v.as_micros() < HOLDOUT_CUTOFF_US,
                            "{} frame {} exchange_trade {} >= cutoff",
                            spec.rel_path,
                            idx,
                            v.as_micros()
                        );
                    }
                }
            }
        }
    }
}

struct GoldenClockLock {
    clock: ReplayClockSource,
    frame_count: u64,
    event_count: u64,
    order_count: u64,
    fill_count: u64,
    cancel_count: u64,
    bbo_trace_sha256: &'static str,
    execution_events_sha256: &'static str,
    ledger_checkpoint_digest: &'static str,
}

const GOLDEN_LOCKS: [(&str, [GoldenClockLock; 2]); 4] = [
    (
        "bybit_linear/bybit_calm_solusdt_20261205_0005.ndjson.gz",
        [
            GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 1_080,
                event_count: 3_031,
                order_count: 5,
                fill_count: 2,
                cancel_count: 2,
                bbo_trace_sha256:
                    "e6da6f76679e2c77be52f7feac268b7c198b85b4968fe0e72ac9c14fde5c90da",
                execution_events_sha256:
                    "67e27d07cab9c7c07cffe75c2dc6e85a09b03f14f88ebb5e2adda0dc513803bc",
                ledger_checkpoint_digest:
                    "e938748b1b98b90b1651c99b8f71d5d9c7552a9544f71fea7bdffeca06201219",
            },
            GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 1_080,
                event_count: 3_031,
                order_count: 5,
                fill_count: 2,
                cancel_count: 2,
                bbo_trace_sha256:
                    "3fe738b99942f9d6f2aa758d403806a6c7371f9e0ef50328c008a15f74730ca4",
                execution_events_sha256:
                    "3c6fe1d84f7f2681fbf563040511dae03cd07b08f9e8206e7fd8f86a3298fb57",
                ledger_checkpoint_digest:
                    "41b907a00f2095f01686448a00788ea54301b6acaa0404fe96a75e4d61eacd8a",
            },
        ],
    ),
    (
        "binance_usdm/binance_calm_solusdt_20261205_0005.ndjson.gz",
        [
            GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 11_973,
                event_count: 11_973,
                order_count: 5,
                fill_count: 1,
                cancel_count: 2,
                bbo_trace_sha256:
                    "428e88c061d8411c38e5987b4f4a3cf83250883ff115b3a7cfae8b8cc81dc6a2",
                execution_events_sha256:
                    "99b83147a4463f92c8a1cba55dd81dfec30f9bbf865a455083b14d0a2523a7b4",
                ledger_checkpoint_digest:
                    "23a8312edf6bd4cad454ef23b08bb64a51a6c9b5d6dcb78ab99d741fb84763f5",
            },
            GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 11_973,
                event_count: 11_973,
                order_count: 5,
                fill_count: 1,
                cancel_count: 2,
                bbo_trace_sha256:
                    "3945c99aa6e5c388c18a475a4bd2e91beabd236082afae29442ba380cfb024de",
                execution_events_sha256:
                    "f8b360156aa852ba9dc4b885e1fcbaad787a23e1149ff751b3c9eedb3ab4295e",
                ledger_checkpoint_digest:
                    "51e9d14551fb40c311cb215f9e40611a5a0b4f4ca6845e89c808b26a5c985a4a",
            },
        ],
    ),
    (
        "bybit_linear/bybit_burst_strkusdt_20261206_0204.ndjson.gz",
        [
            GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 839,
                event_count: 2_772,
                order_count: 5,
                fill_count: 3,
                cancel_count: 2,
                bbo_trace_sha256:
                    "3d951d14c3d49e1d9e53421cc7a19fec0c8bb95b7aa49ebc51aaa567b854697e",
                execution_events_sha256:
                    "00d425fbd817963e5bbe4848e2a07e205e0788452613961c9d78293bb8bd7c4a",
                ledger_checkpoint_digest:
                    "6bf494ba9fe4b30d8671e3ff1df53c0f4b0a0647f60092192ba58dc1f0ec6032",
            },
            GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 839,
                event_count: 2_772,
                order_count: 5,
                fill_count: 2,
                cancel_count: 2,
                bbo_trace_sha256:
                    "5768796a2e6188d5b62c17abd45b6583daa4c7afe20c474dbc42e7ef1f8b3cb1",
                execution_events_sha256:
                    "34edbe9fd8ef1eb45285eef45558ee2875dba6092b20e38802a23ee44374bfed",
                ledger_checkpoint_digest:
                    "f757d5c1d2360c94078ecf60521e82e2a2e43082a40d61ddd73be90188fc53ae",
            },
        ],
    ),
    (
        "binance_usdm/binance_burst_strkusdt_20261206_0204.ndjson.gz",
        [
            GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 9_432,
                event_count: 9_432,
                order_count: 5,
                fill_count: 2,
                cancel_count: 2,
                bbo_trace_sha256:
                    "715c2fe64645aa5966c471b9215e3f32f46db00dc25588d466dbf36f0bacfe7c",
                execution_events_sha256:
                    "879301f2705618573456da3b3cd353b576fbea5349af0904dc59863cdcc67e6a",
                ledger_checkpoint_digest:
                    "eb3e1bd1aaed90d29bb5a03f9e03374594e39a4accde00b5d232c13fd45cb806",
            },
            GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 9_432,
                event_count: 9_432,
                order_count: 5,
                fill_count: 2,
                cancel_count: 2,
                bbo_trace_sha256:
                    "ab6b56fdde6567c7e0502b034aa8d04c9275a276d6eabc64c229f031fb90aecc",
                execution_events_sha256:
                    "5a44a5aff3d054893a03303789103da9c8fb8e296cc24f50a0f609f2f03c316a",
                ledger_checkpoint_digest:
                    "2c1343b927d1b0dfbbf7381ac34a05df2ef1d5a809720a59e01bc5d26c64d544",
            },
        ],
    ),
];

#[test]
fn golden_real_tape_replay_receive_and_venue_clocks() {
    for (idx, spec) in GOLDEN_FIXTURES.iter().enumerate() {
        let (locked_rel, locks) = &GOLDEN_LOCKS[idx];
        assert_eq!(*locked_rel, spec.rel_path);
        let path = fixture_path(spec.rel_path);
        for lock in locks {
            let clock_source = lock.clock;
            let mut sim_cfg =
                SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
                    fill_delay_ms: 5,
                    cancel_delay_ms: 5,
                    modify_delay_ms: Some(5),
                    response_latency_ms: 2,
                    fill_delta_vs_md_ms: 0,
                    clock_mode: ClockMode::VirtualEventTime,
                    replay_clock: clock_source,
                    fill_model: TradeThroughFillModel::Binary,
                    ..Default::default()
                });
            sim_cfg.clock_mode = ClockMode::VirtualEventTime;
            sim_cfg.replay_clock = clock_source;

            let cfg = ReplayConfig::new(spec.venue, clock_source)
                .with_simulator_config(sim_cfg)
                .with_precision(Symbol::new(spec.symbol), precision_for(spec.tick, spec.lot))
                .with_max_allowed_ts_us(HOLDOUT_CUTOFF_US);

            let ends_1 = Arc::new(Mutex::new(0_u64));
            let strat_1 = Box::new(DeterministicProbeStrategy::new(
                spec.venue,
                spec.symbol,
                dec(spec.tick),
                dec(spec.order_qty),
                Arc::clone(&ends_1),
            ));
            let run1 =
                ReplayDriver::run_tape_file(cfg.clone(), &path, strat_1).unwrap_or_else(|e| {
                    panic!("run1 failed for {} ({clock_source:?}): {e}", spec.rel_path)
                });

            let ends_2 = Arc::new(Mutex::new(0_u64));
            let strat_2 = Box::new(DeterministicProbeStrategy::new(
                spec.venue,
                spec.symbol,
                dec(spec.tick),
                dec(spec.order_qty),
                Arc::clone(&ends_2),
            ));
            let run2 = ReplayDriver::run_tape_file(cfg, &path, strat_2).unwrap_or_else(|e| {
                panic!("run2 failed for {} ({clock_source:?}): {e}", spec.rel_path)
            });

            assert_eq!(
                run1, run2,
                "bit-exact determinism violated for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(run1.fixture_sha256, spec.expected_sha256);
            assert_eq!(run1.frame_count, lock.frame_count);
            assert_eq!(run1.event_count, lock.event_count);
            assert_eq!(run1.order_count, lock.order_count);
            assert_eq!(run1.fill_count, lock.fill_count);
            assert_eq!(run1.cancel_count, lock.cancel_count);
            assert_eq!(
                run1.crossed_frames, 0,
                "crossed_frames must be 0 for {} ({clock_source:?})",
                spec.rel_path
            );
            if spec.is_bybit {
                assert_eq!(
                    run1.gapped_frames, 0,
                    "Bybit gapped_frames must be 0 for {}",
                    spec.rel_path
                );
            }
            assert_eq!(
                run1.packet_end_count, run1.frame_count,
                "1:1 packet_end boundary"
            );
            assert_eq!(*ends_1.lock().expect("lock"), run1.frame_count);
            assert_eq!(
                run1.bbo_trace_sha256, lock.bbo_trace_sha256,
                "pinned bbo digest for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(
                run1.execution_events_sha256, lock.execution_events_sha256,
                "pinned exec digest for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(
                run1.ledger_checkpoint_digest, lock.ledger_checkpoint_digest,
                "pinned ledger digest for {} ({clock_source:?})",
                spec.rel_path
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BoundaryTrace {
    ExecReport(Timestamp, &'static str),
    MarketDispatch(Timestamp, &'static str, Decimal, Decimal),
    PacketEnd(Timestamp),
}

struct BoundaryOrderingStrategy {
    venue: VenueId,
    symbol: Symbol,
    placed_once: bool,
    trace: Arc<Mutex<Vec<BoundaryTrace>>>,
}

impl Strategy for BoundaryOrderingStrategy {
    fn name(&self) -> &str {
        "boundary_ordering_probe"
    }

    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let kind = match event {
            MarketEvent::Snapshot(_) => "snapshot",
            MarketEvent::Update(_) => "update",
            MarketEvent::Trade(_) => "trade",
            _ => "other",
        };
        let (bid, ask) = context
            .book
            .and_then(|b| Some((b.bid_prices.first()?.0, b.ask_prices.first()?.0)))
            .unwrap_or((Decimal::ZERO, Decimal::ZERO));
        self.trace
            .lock()
            .expect("lock")
            .push(BoundaryTrace::MarketDispatch(
                event.ordering_timestamp_us().unwrap_or(0),
                kind,
                bid,
                ask,
            ));
        if !self.placed_once && matches!(event, MarketEvent::Snapshot(_)) {
            self.placed_once = true;
            return vec![make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(dec("100")),
                dec("1"),
                self.name(),
            )];
        }
        Vec::new()
    }

    fn on_packet_end(&mut self, packet_ts_us: Timestamp) {
        self.trace
            .lock()
            .expect("lock")
            .push(BoundaryTrace::PacketEnd(packet_ts_us));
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
        _ledger: &dyn LedgerReadView,
    ) {
        let (ts, tag) = match event {
            ExecutionEvent::OrderNew { timestamp, .. } => (*timestamp, "new"),
            ExecutionEvent::OrderAck { timestamp, .. } => (*timestamp, "ack"),
            ExecutionEvent::Fill { timestamp, .. } => (*timestamp, "fill"),
            ExecutionEvent::OrderCompleted { timestamp, .. } => (*timestamp, "done"),
            _ => return,
        };
        self.trace
            .lock()
            .expect("lock")
            .push(BoundaryTrace::ExecReport(ts, tag));
    }

    fn initialize(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }

    fn shutdown(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }
}

fn synthetic_ts(ts_us: Timestamp) -> MarketDataTimestamps {
    MarketDataTimestamps {
        exchange_event: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_publish: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_trade: None,
        local_receive: Some(LocalReceiveTimestamp::new(ts_us)),
    }
}

fn make_snapshot(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq: u64,
    bid: &str,
    ask: &str,
    is_synthetic: bool,
) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(dec(bid)),
            quantity: Quantity(dec("10")),
        }],
        asks: vec![BookLevel {
            price: Price(dec(ask)),
            quantity: Quantity(dec("10")),
        }],
        sequence: seq,
        source_venue: Some(venue),
        timestamps: synthetic_ts(ts_us),
        provider_identity: None,
        is_synthetic,
    })
}

fn make_update(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq: u64,
    bid: &str,
    ask: &str,
    is_synthetic: bool,
) -> MarketEvent {
    MarketEvent::Update(BookUpdate {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(dec(bid)),
            quantity: Quantity(dec("10")),
        }],
        asks: vec![BookLevel {
            price: Price(dec(ask)),
            quantity: Quantity(dec("10")),
        }],
        first_sequence: Some(seq),
        sequence: seq,
        is_snapshot: false,
        source_venue: Some(venue),
        timestamps: synthetic_ts(ts_us),
        is_synthetic,
    })
}

fn make_trade(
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
        timestamps: synthetic_ts(ts_us),
        aggregate: None,
    })
}

#[test]
fn wire_frame_packet_boundary_ordering_and_on_packet_end() {
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;
    let t1: Timestamp = t0 + 10_000; // +10ms: OrderAck due exactly at t1

    let frames = vec![
        ReplayTapeFrame {
            stream: "bybit_ob200".into(),
            recv_ts_us: t0,
            replay_ts_us: t0,
            events: vec![make_snapshot(venue, symbol, t0, 1, "100", "101", false)],
        },
        ReplayTapeFrame {
            stream: "bybit_trades".into(),
            recv_ts_us: t1,
            replay_ts_us: t1,
            // Multi-event wire frame: book delta (tightening BBO to 100.5 / 100.75) + 3 batched trades
            events: vec![
                make_update(venue, symbol, t1, 2, "100.5", "100.75", false),
                make_trade(venue, symbol, t1, "100.5", "1", Side::Sell, "t1"),
                make_trade(venue, symbol, t1, "100.5", "2", Side::Sell, "t2"),
                make_trade(venue, symbol, t1, "100.5", "3", Side::Sell, "t3"),
            ],
        },
    ];

    let sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
        fill_delay_ms: 5,
        cancel_delay_ms: 5,
        modify_delay_ms: Some(5),
        response_latency_ms: 5, // submit 5ms + response 5ms = 10ms -> OrderAck lands at exact t1
        fill_delta_vs_md_ms: 0,
        clock_mode: ClockMode::VirtualEventTime,
        replay_clock: ReplayClockSource::Receive,
        fill_model: TradeThroughFillModel::Binary,
        ..Default::default()
    });
    let cfg = ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(sim_cfg);

    let trace = Arc::new(Mutex::new(Vec::new()));
    let strat = Box::new(BoundaryOrderingStrategy {
        venue,
        symbol: Symbol::new(symbol),
        placed_once: false,
        trace: Arc::clone(&trace),
    });

    let summary = ReplayDriver::run_frames(
        cfg,
        "synthetic_boundary".into(),
        &frames,
        TapeLoadStats::default(),
        strat,
    )
    .expect("replay succeeds");

    assert_eq!(summary.frame_count, 2);
    assert_eq!(summary.event_count, 5);
    assert_eq!(summary.packet_end_count, 2);

    let log = trace.lock().expect("lock");
    let ack_idx = log
        .iter()
        .position(|e| matches!(e, BoundaryTrace::ExecReport(ts, "ack") if *ts == t1))
        .expect("OrderAck at t1");
    let first_t1_md_idx = log
        .iter()
        .position(|e| matches!(e, BoundaryTrace::MarketDispatch(ts, _, _, _) if *ts == t1))
        .expect("first t1 market dispatch");
    let t1_packet_end_idx = log
        .iter()
        .position(|e| matches!(e, BoundaryTrace::PacketEnd(ts) if *ts == t1))
        .expect("t1 PacketEnd");

    // Phase B drains OrderAck (<= t1) strictly BEFORE Phase C dispatches any event of frame t1.
    assert!(
        ack_idx < first_t1_md_idx,
        "Phase B exec report must precede Phase C dispatch: {log:?}"
    );

    // Phase A applied the book update (bid=100.5, ask=100.75) before Phase C ran ANY event of frame t1.
    let t1_dispatches: Vec<&BoundaryTrace> = log
        .iter()
        .filter(|e| matches!(e, BoundaryTrace::MarketDispatch(ts, _, _, _) if *ts == t1))
        .collect();
    assert_eq!(
        t1_dispatches.len(),
        4,
        "all 4 events of frame t1 dispatched"
    );
    for d in &t1_dispatches {
        assert!(
            matches!(d, BoundaryTrace::MarketDispatch(_, _, b, a) if *b == dec("100.5") && *a == dec("100.75")),
            "every event in frame t1 must see updated Phase A BBO (100.5/100.75), got {d:?}"
        );
    }

    // Phase D runs on_packet_end ONCE AFTER all 4 events of frame t1.
    let last_t1_md_idx = log
        .iter()
        .rposition(|e| matches!(e, BoundaryTrace::MarketDispatch(ts, _, _, _) if *ts == t1))
        .expect("last t1 market dispatch");
    assert!(
        t1_packet_end_idx > last_t1_md_idx,
        "PacketEnd must follow all events in packet"
    );
    let packet_end_total = log
        .iter()
        .filter(|e| matches!(e, BoundaryTrace::PacketEnd(_)))
        .count();
    assert_eq!(
        packet_end_total, 2,
        "exactly one on_packet_end per wire frame"
    );
}

#[test]
fn is_synthetic_book_updates_are_ignored_by_simulator() {
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = Symbol::new("SOLUSDT");
    let t0: Timestamp = 1_796_429_100_000_000;

    // 1. BookBudget rejects synthetic DisplayedBookSnapshot directly.
    let mut budget = BookBudget::default();
    let real_snap = DisplayedBookSnapshot::new(
        1,
        t0,
        t0,
        vec![DisplayedBookLevel {
            price: Price(dec("100")),
            quantity: Quantity(dec("10")),
        }],
        vec![DisplayedBookLevel {
            price: Price(dec("101")),
            quantity: Quantity(dec("10")),
        }],
    );
    assert!(budget.observe(&real_snap, t0));
    let synth_snap = DisplayedBookSnapshot::new(
        2,
        t0 + 1_000,
        t0 + 1_000,
        vec![DisplayedBookLevel {
            price: Price(dec("90")),
            quantity: Quantity(dec("10")),
        }],
        vec![DisplayedBookLevel {
            price: Price(dec("91")),
            quantity: Quantity(dec("10")),
        }],
    )
    .with_synthetic(true);
    assert!(!budget.observe(&synth_snap, t0 + 1_000));

    // 2. VirtualEventTime simulator ignores synthetic snapshots & updates with zero book mutation or fills.
    let vsim_cfg = SimulatedExecutionConfig {
        clock_mode: ClockMode::VirtualEventTime,
        submit_latency_ms: 0,
        response_latency_ms: 0,
        ..Default::default()
    };
    let mut vsim = SimulatedExecutionClient::try_new_virtual(venue, vsim_cfg).expect("vsim");

    // Before any real book exists, synthetic book cannot seed BBO or allow placement.
    vsim.on_market_event_virtual(
        &make_snapshot(venue, "SOLUSDT", t0, 1, "100", "101", true),
        t0,
    )
    .expect("ignore synthetic snapshot");
    assert_eq!(vsim.bbo_virtual(&symbol), None);

    // Seed real book (100 / 101) and place passive resting Buy at 99.50.
    vsim.on_market_event_virtual(
        &make_snapshot(venue, "SOLUSDT", t0 + 1_000, 2, "100", "101", false),
        t0 + 1_000,
    )
    .expect("apply real snapshot");
    assert_eq!(
        vsim.bbo_virtual(&symbol),
        Some((Price(dec("100")), Price(dec("101"))))
    );

    let intent = make_limit_intent(
        venue,
        "SOLUSDT",
        Side::Buy,
        Price(dec("99.50")),
        dec("1"),
        "synth_test",
    );
    let mut env = OrderIntentEnvelope::new(intent, Default::default());
    env.account_id = Some(AccountId("replay_sim".into()));
    vsim.place_order_virtual(&env, t0 + 2_000)
        .expect("place order");
    vsim.advance_virtual_deadlines_up_to(t0 + 2_000)
        .expect("activate");
    let initial_events = vsim.drain_due_events(t0 + 2_000);
    assert!(
        initial_events
            .iter()
            .all(|e| !matches!(e, ExecutionEvent::Fill { .. })),
        "resting order at 99.50 should not fill at 100/101"
    );

    // Feed crossing synthetic snapshot & crossing synthetic update (ask=98 < limit=99.50).
    vsim.on_market_event_virtual(
        &make_snapshot(venue, "SOLUSDT", t0 + 3_000, 3, "97", "98", true),
        t0 + 3_000,
    )
    .expect("ignore crossing synthetic snapshot");
    vsim.on_market_event_virtual(
        &make_update(venue, "SOLUSDT", t0 + 4_000, 4, "96", "97", true),
        t0 + 4_000,
    )
    .expect("ignore crossing synthetic update");

    assert_eq!(
        vsim.bbo_virtual(&symbol),
        Some((Price(dec("100")), Price(dec("101")))),
        "synthetic book events must not mutate simulator BBO"
    );
    let post_synth = vsim.drain_due_events(t0 + 10_000);
    assert!(
        post_synth.is_empty(),
        "synthetic book events must emit zero fills/rejects, got {post_synth:?}"
    );

    // 3. WallClock simulator path also ignores synthetic books in MarketView (fail-closed, zero fills).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    rt.block_on(async {
        let mut wsim = SimulatedExecutionClient::new(venue);
        let mut synth_topn = TopNSnapshot::new(symbol.clone(), 5);
        if let MarketEvent::Snapshot(snap) =
            make_snapshot(venue, "SOLUSDT", t0, 1, "50", "51", true)
        {
            synth_topn.update_from_snapshot(&snap);
        }
        assert!(
            synth_topn.is_synthetic,
            "TopNSnapshot preserves is_synthetic"
        );
        let mut view = MarketView {
            orderbooks: Default::default(),
            arbitrage_opportunities: Vec::new(),
            timestamp: t0,
            version: 1,
        };
        view.orderbooks.insert(
            VenueSymbol::new(venue, symbol.clone()),
            Arc::new(synth_topn),
        );
        let publisher = Arc::new(snapshot::ArcSwapPublisher::new(view));
        wsim.bind_market_reader(publisher);
        wsim.connect().await.expect("connect");
        let res = wsim
            .place_order(make_limit_intent(
                venue,
                "SOLUSDT",
                Side::Buy,
                Price(dec("51")),
                dec("1"),
                "wallclock_synth_test",
            ))
            .await;
        assert!(
            res.is_err(),
            "WallClock simulator must ignore synthetic books and refuse synthetic fills"
        );
    });
}

struct CausalityProbeStrategy {
    venue: VenueId,
    symbol: Symbol,
    submit_a_ts: Timestamp,
    submit_b_ts: Timestamp,
    events: Arc<Mutex<Vec<(Timestamp, String, Decimal)>>>,
}

impl Strategy for CausalityProbeStrategy {
    fn name(&self) -> &str {
        "causality_probe"
    }

    fn on_market_event(
        &mut self,
        _event: &MarketEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        _context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let ts = event.ordering_timestamp_us().unwrap_or(0);
        let tag = match event {
            MarketEvent::Snapshot(_) => "md_snapshot",
            MarketEvent::Update(_) => "md_update",
            MarketEvent::Trade(_) => "md_trade",
            _ => "md_other",
        };
        self.events
            .lock()
            .expect("lock")
            .push((ts, tag.to_string(), Decimal::ZERO));
        if ts == self.submit_a_ts {
            return vec![make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(dec("100")),
                dec("1"),
                self.name(),
            )];
        }
        if ts == self.submit_b_ts {
            return vec![make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(dec("100")),
                dec("2"),
                self.name(),
            )];
        }
        Vec::new()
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
        let pos = ledger
            .account()
            .positions
            .get(&self.symbol)
            .map_or(Decimal::ZERO, |p| p.quantity.0);
        match event {
            ExecutionEvent::OrderAck {
                order_id,
                timestamp,
            } => {
                self.events.lock().expect("lock").push((
                    *timestamp,
                    format!("ack:{}", order_id.0),
                    pos,
                ));
            }
            ExecutionEvent::Fill {
                order_id,
                quantity,
                timestamp,
                ..
            } => {
                self.events.lock().expect("lock").push((
                    *timestamp,
                    format!("fill:{}:{}", order_id.0, quantity.0.normalize()),
                    pos,
                ));
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
            } => {
                self.events.lock().expect("lock").push((
                    *timestamp,
                    format!("cancel:{}", order_id.0),
                    pos,
                ));
            }
            _ => {}
        }
    }

    fn initialize(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }

    fn shutdown(&mut self) -> hft_core::HftResult<()> {
        Ok(())
    }
}

#[test]
fn response_latency_and_negative_fill_delta_causality_e2e() {
    let venue = VenueId::BYBIT_LINEAR;
    let symbol = "SOLUSDT";

    // Part A: All 4 invalid replay clock / causality configs fail closed.
    let invalid_cases = [
        (
            "negative fill_delta on Venue clock",
            ReplayClockSource::Venue,
            -10_i64,
            25_u64,
            25_u64,
            25_u64,
        ),
        (
            "submit_latency < |fill_delta|",
            ReplayClockSource::Receive,
            -20_i64,
            10_u64,
            25_u64,
            25_u64,
        ),
        (
            "cancel_latency < |fill_delta|",
            ReplayClockSource::Receive,
            -20_i64,
            25_u64,
            10_u64,
            25_u64,
        ),
        (
            "modify_latency < |fill_delta|",
            ReplayClockSource::Receive,
            -20_i64,
            25_u64,
            25_u64,
            10_u64,
        ),
    ];
    for (label, clock, fill_delta, submit_ms, cancel_ms, modify_ms) in invalid_cases {
        let tt = TradeThroughPaperConfig {
            fill_delay_ms: submit_ms,
            cancel_delay_ms: cancel_ms,
            modify_delay_ms: Some(modify_ms),
            response_latency_ms: 5,
            fill_delta_vs_md_ms: fill_delta,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: clock,
            ..Default::default()
        };
        assert!(
            tt.validate_replay_clock().is_err(),
            "TradeThroughPaperConfig must reject {label}"
        );
        let sim_cfg = SimulatedExecutionConfig::from_trade_through(tt);
        assert!(
            SimulatedExecutionClient::try_new_virtual(venue, sim_cfg.clone()).is_err(),
            "SimulatedExecutionClient must reject {label}"
        );
        let rcfg = ReplayConfig::new(venue, clock).with_simulator_config(sim_cfg);
        let dummy = Box::new(CausalityProbeStrategy {
            venue,
            symbol: Symbol::new(symbol),
            submit_a_ts: 0,
            submit_b_ts: 0,
            events: Arc::new(Mutex::new(Vec::new())),
        });
        assert!(
            ReplayDriver::run_frames(rcfg, "invalid".into(), &[], TapeLoadStats::default(), dummy)
                .is_err(),
            "ReplayDriver must reject {label}"
        );
    }

    // Part B: response_latency_ms = 15 delays OrderAck, Fill, and OrderCanceled by exact 15_000 us.
    let base_us: Timestamp = 1_796_429_100_000_000;
    let sim_cfg_resp = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
        fill_delay_ms: 10,
        cancel_delay_ms: 10,
        modify_delay_ms: Some(10),
        response_latency_ms: 15,
        fill_delta_vs_md_ms: 0,
        clock_mode: ClockMode::VirtualEventTime,
        replay_clock: ReplayClockSource::Receive,
        fill_model: TradeThroughFillModel::Binary,
        ..Default::default()
    });
    let mut sim = SimulatedExecutionClient::try_new_virtual(venue, sim_cfg_resp).expect("sim");
    sim.on_market_event_virtual(
        &make_snapshot(venue, symbol, base_us, 1, "100", "101", false),
        base_us,
    )
    .expect("seed book");

    let mut env1 = OrderIntentEnvelope::new(
        make_limit_intent(
            venue,
            symbol,
            Side::Buy,
            Price(dec("100")),
            dec("1"),
            "resp",
        ),
        Default::default(),
    );
    env1.account_id = Some(AccountId("replay_sim".into()));
    let oid1 = sim.place_order_virtual(&env1, base_us).expect("place 1");
    let mut env2 = OrderIntentEnvelope::new(
        make_limit_intent(venue, symbol, Side::Buy, Price(dec("95")), dec("1"), "resp"),
        Default::default(),
    );
    env2.account_id = Some(AccountId("replay_sim".into()));
    let oid2 = sim.place_order_virtual(&env2, base_us).expect("place 2");
    let _ = sim.drain_due_events(base_us); // drain OrderNew

    // Submit completes at base_us + 10_000; OrderAck becomes visible at exact base_us + 25_000.
    sim.advance_virtual_deadlines_up_to(base_us + 10_000)
        .expect("activate");
    assert!(
        sim.drain_due_events(base_us + 24_999).is_empty(),
        "OrderAck must NOT be visible before +15ms response_latency"
    );
    let acks = sim.drain_due_events(base_us + 25_000);
    assert_eq!(acks.len(), 2, "both OrderAcks visible at exact +15_000 us");
    assert!(acks.iter().all(|e| matches!(e, ExecutionEvent::OrderAck { timestamp, .. } if *timestamp == base_us + 25_000)));

    // Trade crosses oid1 at base_us + 50_000; Fill visible at exact base_us + 65_000.
    sim.on_market_event_virtual(
        &make_trade(
            venue,
            symbol,
            base_us + 50_000,
            "99.5",
            "5",
            Side::Sell,
            "tr1",
        ),
        base_us + 50_000,
    )
    .expect("trade");
    assert!(
        sim.drain_due_events(base_us + 64_999).is_empty(),
        "Fill must NOT be visible before +15ms response_latency"
    );
    let fills = sim.drain_due_events(base_us + 65_000);
    assert!(fills.iter().any(|e| matches!(
        e,
        ExecutionEvent::Fill { order_id, timestamp, .. }
            if *order_id == oid1 && *timestamp == base_us + 65_000
    )));

    // Cancel oid2 at base_us + 70_000 (effective +10ms = +80_000); OrderCanceled visible at exact +95_000.
    sim.cancel_order_virtual(&oid2, base_us + 70_000)
        .expect("cancel");
    sim.advance_virtual_deadlines_up_to(base_us + 80_000)
        .expect("cancel effective");
    assert!(
        sim.drain_due_events(base_us + 94_999).is_empty(),
        "OrderCanceled must NOT be visible before +15ms response_latency"
    );
    let cancels = sim.drain_due_events(base_us + 95_000);
    assert!(cancels.iter().any(|e| matches!(
        e,
        ExecutionEvent::OrderCanceled { order_id, timestamp }
            if *order_id == oid2 && *timestamp == base_us + 95_000
    )));

    // Part C: Valid negative fill_delta_vs_md_ms = -20 (submit=25, cancel=25, modify=25, response=5, Receive).
    // Frame 0 (t=0): strategy submits Order A (qty 1, eligible at +25ms, ack at +30ms).
    // Frame 1 (t=frame2 - 10ms = +90ms): strategy submits Order B (qty 2, eligible at +115ms).
    // Frame 2 (t=+100ms): crossing Sell trade at 99.5 -> simulator matches at exchange_ts = +80ms,
    //   delivering Order A's private Fill at +85ms = frame2_recv_us - 15_000 < frame2_recv_us!
    //   Order B (submitted at frame2_recv_us - 10_000) MUST NOT match Frame 2!
    let t_f0 = base_us;
    let t_f1 = base_us + 90_000;
    let t_f2 = base_us + 100_000;
    let frames = vec![
        ReplayTapeFrame {
            stream: "bybit_ob200".into(),
            recv_ts_us: t_f0,
            replay_ts_us: t_f0,
            events: vec![make_snapshot(venue, symbol, t_f0, 1, "100", "101", false)],
        },
        ReplayTapeFrame {
            stream: "bybit_ob200".into(),
            recv_ts_us: t_f1,
            replay_ts_us: t_f1,
            events: vec![make_update(venue, symbol, t_f1, 2, "100", "101", false)],
        },
        ReplayTapeFrame {
            stream: "bybit_trades".into(),
            recv_ts_us: t_f2,
            replay_ts_us: t_f2,
            events: vec![make_trade(
                venue,
                symbol,
                t_f2,
                "99.5",
                "10",
                Side::Sell,
                "wick",
            )],
        },
    ];

    let neg_sim_cfg = SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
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
    let neg_cfg =
        ReplayConfig::new(venue, ReplayClockSource::Receive).with_simulator_config(neg_sim_cfg);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let strat = Box::new(CausalityProbeStrategy {
        venue,
        symbol: Symbol::new(symbol),
        submit_a_ts: t_f0,
        submit_b_ts: t_f1,
        events: Arc::clone(&trace),
    });

    let summary = ReplayDriver::run_frames(
        neg_cfg,
        "neg_delta_causality".into(),
        &frames,
        TapeLoadStats::default(),
        strat,
    )
    .expect("negative fill_delta replay succeeds");

    // Exactly 2 orders submitted (A and B), and ONLY Order A (qty 1) filled — zero lookahead leak on Order B!
    assert_eq!(summary.order_count, 2);
    assert_eq!(
        summary.fill_count, 1,
        "Order B submitted at frame2 - 10ms must NOT match Frame 2"
    );

    let events = trace.lock().expect("lock");
    let fill_pos = events
        .iter()
        .position(|(ts, tag, pos)| {
            *ts == t_f2 - 15_000 && tag.starts_with("fill:sim_BYBIT_LINEAR_1:1") && *pos == dec("1")
        })
        .unwrap_or_else(|| {
            panic!("expected Order A fill at frame2_recv_us - 15_000 with ledger pos=1, got {events:?}")
        });
    let md_f2_pos = events
        .iter()
        .position(|(ts, tag, _)| *ts == t_f2 && tag == "md_trade")
        .expect("public MD trade frame 2");
    assert!(
        fill_pos < md_f2_pos,
        "private Fill at frame2 - 15ms must reach AccountLedger & strategy strictly BEFORE public MD at frame2: {events:?}"
    );
}

#[test]
fn bybit_cts_and_binance_usdm_t_venue_timestamp_parity() {
    // 1. Real Bybit Dec 5 calm fixture: seed snapshot (no cts -> fallback ts) + delta (top-level cts) + trade (T).
    let bybit_path = fixture_path(GOLDEN_FIXTURES[0].rel_path);
    let bybit_file = std::fs::File::open(&bybit_path).expect("open bybit fixture");
    let bybit_reader = BufReader::new(GzDecoder::new(bybit_file));
    let mut seqs = HashMap::new();
    let mut verified_bybit_snap = false;
    let mut verified_bybit_delta = false;
    let mut verified_bybit_trade = false;

    for line in bybit_reader.lines() {
        let line = line.expect("read line");
        let rec: serde_json::Value = serde_json::from_str(&line).expect("json");
        let stream = rec["stream"].as_str().expect("stream");
        let recv_us = rec["event"]["r"].as_u64().expect("r") * 1_000;
        let d = &rec["event"]["d"];
        let mut payload = serde_json::to_vec(d).expect("serialize d");
        let events = parse_bybit_ws_message_with_recv_ts(
            &mut payload,
            &mut seqs,
            false,
            VenueId::BYBIT_LINEAR,
            recv_us,
        )
        .expect("parse bybit");

        if stream == "bybit_ob200" && d["type"].as_str() == Some("snapshot") && !verified_bybit_snap
        {
            let ts = events[0].timestamps().expect("timestamps");
            let expected_ts_us = d["ts"].as_u64().expect("ts") * 1_000;
            let expected_event_us = d["cts"]
                .as_u64()
                .unwrap_or_else(|| d["ts"].as_u64().unwrap())
                * 1_000;
            assert_eq!(
                ts.exchange_event.map(|v| v.as_micros()),
                Some(expected_event_us)
            );
            assert_eq!(
                ts.exchange_publish.map(|v| v.as_micros()),
                Some(expected_ts_us)
            );
            assert_eq!(ts.local_receive.map(|v| v.as_micros()), Some(recv_us));
            verified_bybit_snap = true;
        } else if stream == "bybit_ob200"
            && d["type"].as_str() == Some("delta")
            && d["cts"].is_u64()
            && !verified_bybit_delta
        {
            let ts = events[0].timestamps().expect("timestamps");
            let expected_cts_us = d["cts"].as_u64().expect("cts") * 1_000;
            let expected_pub_us = d["ts"].as_u64().expect("ts") * 1_000;
            assert_eq!(
                ts.exchange_event.map(|v| v.as_micros()),
                Some(expected_cts_us)
            );
            assert_eq!(
                ts.exchange_publish.map(|v| v.as_micros()),
                Some(expected_pub_us)
            );
            assert_eq!(ts.local_receive.map(|v| v.as_micros()), Some(recv_us));
            verified_bybit_delta = true;
        } else if stream == "bybit_trades" && !verified_bybit_trade {
            let first_trade_t_us = d["data"][0]["T"].as_u64().expect("T") * 1_000;
            let expected_pub_us = d["ts"].as_u64().expect("ts") * 1_000;
            let ts = events[0].timestamps().expect("timestamps");
            assert_eq!(
                ts.exchange_event.map(|v| v.as_micros()),
                Some(first_trade_t_us)
            );
            assert_eq!(
                ts.exchange_trade.map(|v| v.as_micros()),
                Some(first_trade_t_us)
            );
            assert_eq!(
                ts.exchange_publish.map(|v| v.as_micros()),
                Some(expected_pub_us)
            );
            assert_eq!(ts.local_receive.map(|v| v.as_micros()), Some(recv_us));
            verified_bybit_trade = true;
        }
        if verified_bybit_snap && verified_bybit_delta && verified_bybit_trade {
            break;
        }
    }
    assert!(verified_bybit_snap && verified_bybit_delta && verified_bybit_trade);

    // 2. Real Binance USD-M Dec 5 calm fixture: @depth20@100ms, @bookTicker, @aggTrade.
    let binance_path = fixture_path(GOLDEN_FIXTURES[1].rel_path);
    let binance_file = std::fs::File::open(&binance_path).expect("open binance fixture");
    let binance_reader = BufReader::new(GzDecoder::new(binance_file));
    let mut verified_depth20 = false;
    let mut verified_bookticker = false;
    let mut verified_aggtrade = false;

    for line in binance_reader.lines() {
        let line = line.expect("read line");
        let rec: serde_json::Value = serde_json::from_str(&line).expect("json");
        let stream = rec["stream"].as_str().expect("stream");
        let recv_us = rec["event"]["r"].as_u64().expect("r") * 1_000;
        let d = &rec["event"]["d"];
        let mut payload = serde_json::to_vec(d).expect("serialize d");
        let event =
            parse_binance_ws_frame_with_recv_ts(&mut payload, VenueId::BINANCE_FUTURES, recv_us)
                .expect("parse binance")
                .expect("some event");
        let ts = event.timestamps().expect("timestamps");
        let data = &d["data"];
        let expected_t_us = data["T"].as_u64().expect("T") * 1_000;
        let expected_e_us = data["E"].as_u64().expect("E") * 1_000;

        assert_eq!(
            ts.exchange_event.map(|v| v.as_micros()),
            Some(expected_t_us)
        );
        assert_eq!(
            ts.exchange_publish.map(|v| v.as_micros()),
            Some(expected_e_us)
        );
        assert_eq!(ts.local_receive.map(|v| v.as_micros()), Some(recv_us));

        match stream {
            "binance_depth20" => verified_depth20 = true,
            "binance_bookticker" => verified_bookticker = true,
            "binance_aggtrade" => verified_aggtrade = true,
            _ => {}
        }
        if verified_depth20 && verified_bookticker && verified_aggtrade {
            break;
        }
    }
    assert!(verified_depth20 && verified_bookticker && verified_aggtrade);
}
