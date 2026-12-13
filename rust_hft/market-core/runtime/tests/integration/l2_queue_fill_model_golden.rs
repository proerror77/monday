#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engine::aggregation::{AggregationEngine, MarketView, TopNSnapshot};
use hft_core::{
    AccountId, DecimalStep, ExchangeEventTimestamp, InstrumentPrecision, LocalReceiveTimestamp,
    LotQty, MarketDataTimestamps, OrderId, OrderType, Price, Quantity, Side, Symbol, TimeInForce,
    Timestamp, VenueId, VenueSymbol,
};
use ports::{
    AccountView, BookLevel, BookUpdate, ExecutionClient, ExecutionEvent, LedgerReadView,
    MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle,
    OrderIntentSpec, Strategy, StrategyContext, TopOfBook, Trade,
};
use runtime::replay::{ReplayConfig, ReplayDriver};
use runtime::system_builder::{
    ClockMode, InstrumentId, L2QueueConfig, ReplayClockSource, SimulatedExecutionClient,
    SimulatedExecutionConfig, SystemBuilder, SystemConfig, TradeThroughFillModel,
    TradeThroughPaperConfig, VenueCapabilities, VenueConfig, VenueType,
};
use rust_decimal::Decimal;
use tokio::time::Instant;

const HOLDOUT_CUTOFF_US: Timestamp = 1_796_688_000_000_000;

struct FixtureSpec {
    rel_path: &'static str,
    venue: VenueId,
    symbol: &'static str,
    tick: &'static str,
    lot: &'static str,
    order_qty: &'static str,
    expected_sha256: &'static str,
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
    tif: TimeInForce,
    strategy_id: &str,
) -> OrderIntent {
    OrderIntent::crypto_spot(
        OrderIntentSpec {
            symbol: Symbol::new(symbol),
            side,
            quantity: Quantity(qty),
            order_type: OrderType::Limit,
            price: Some(price),
            time_in_force: tif,
            strategy_id: strategy_id.to_string(),
        },
        Some(venue),
    )
}

/// Deterministic strategy probing touch limits, deeper limits (InView on Bybit OB200
/// vs OutOfView on Binance depth20), and far cancellable limits on real tapes.
struct L2QueueProbeStrategy {
    venue: VenueId,
    symbol: Symbol,
    tick: Decimal,
    qty: Decimal,
    book_ticks_seen: u64,
    placed_touch_count: u32,
    placed_deep_count: u32,
    placed_cancel_count: u32,
    pending_cancellable: Vec<(OrderId, u64)>,
    cancel_queue: Vec<OrderId>,
    cancel_slots_pending: usize,
    packet_ends_observed: Arc<Mutex<u64>>,
}

impl L2QueueProbeStrategy {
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
            book_ticks_seen: 0,
            placed_touch_count: 0,
            placed_deep_count: 0,
            placed_cancel_count: 0,
            pending_cancellable: Vec::new(),
            cancel_queue: Vec::new(),
            cancel_slots_pending: 0,
            packet_ends_observed,
        }
    }
}

impl Strategy for L2QueueProbeStrategy {
    fn name(&self) -> &str {
        "l2_queue_probe"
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
            if self.book_ticks_seen >= ack_tick.saturating_add(4) {
                self.cancel_queue.push(oid);
            } else {
                remaining.push((oid, ack_tick));
            }
        }
        self.pending_cancellable = remaining;

        let mut out = Vec::new();
        // Touch & near-touch passive orders across calm and burst ticks.
        if self.placed_touch_count < 4 && matches!(self.book_ticks_seen, 2 | 15 | 35 | 60) {
            self.placed_touch_count += 1;
            let side = if self.placed_touch_count % 2 == 1 {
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
                TimeInForce::GTC,
                self.name(),
            ));
        }

        // Deep bid (-25 ticks): InView on Bybit OB200, OutOfView on Binance depth20.
        if self.placed_deep_count == 0 && self.book_ticks_seen == 10 {
            self.placed_deep_count += 1;
            let deep_bid = (best_bid.0 - self.tick * Decimal::from(25)).max(self.tick);
            out.push(make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(deep_bid),
                self.qty,
                TimeInForce::GTC,
                self.name(),
            ));
        }

        // Far resting orders that cancel deterministically after resting through book updates.
        if self.placed_cancel_count < 2 && matches!(self.book_ticks_seen, 6 | 30) {
            self.placed_cancel_count += 1;
            self.cancel_slots_pending += 1;
            let far_bid = (best_bid.0 - self.tick * Decimal::from(50)).max(self.tick);
            out.push(make_limit_intent(
                self.venue,
                self.symbol.as_str(),
                Side::Buy,
                Price(far_bid),
                self.qty,
                TimeInForce::GTC,
                self.name(),
            ));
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
            if self.cancel_slots_pending > 0 {
                if let Some(order) = ledger.order_info_by_id(order_id) {
                    if order.side == Side::Buy {
                        self.cancel_slots_pending -= 1;
                        self.pending_cancellable
                            .push((order_id.clone(), self.book_ticks_seen));
                    }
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

struct L2GoldenClockLock {
    clock: ReplayClockSource,
    frame_count: u64,
    event_count: u64,
    order_count: u64,
    fill_count: u64,
    cancel_count: u64,
    in_view_anchors: u64,
    flicker_filtered: u64,
    passive_book_cross_fills: u64,
    trades_first_dedup: u64,
    bbo_trace_sha256: &'static str,
    execution_events_sha256: &'static str,
    ledger_checkpoint_digest: &'static str,
}

const L2_GOLDEN_LOCKS: [(&str, [L2GoldenClockLock; 2]); 4] = [
    (
        "bybit_linear/bybit_calm_solusdt_20261205_0005.ndjson.gz",
        [
            L2GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 1_080,
                event_count: 3_031,
                order_count: 7,
                fill_count: 5,
                cancel_count: 2,
                in_view_anchors: 7,
                flicker_filtered: 66,
                passive_book_cross_fills: 1,
                trades_first_dedup: 2,
                bbo_trace_sha256:
                    "e6da6f76679e2c77be52f7feac268b7c198b85b4968fe0e72ac9c14fde5c90da",
                execution_events_sha256:
                    "d9155315465af3dc14bb05559a0e7ab222561439c11e93ec57546dd6dc008cc0",
                ledger_checkpoint_digest:
                    "5f56c1e124475c6602322ff1ed1ad26479efe5a5ac81a4453d0730fb83ca73a0",
            },
            L2GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 1_080,
                event_count: 3_031,
                order_count: 7,
                fill_count: 5,
                cancel_count: 2,
                in_view_anchors: 7,
                flicker_filtered: 66,
                passive_book_cross_fills: 1,
                trades_first_dedup: 2,
                bbo_trace_sha256:
                    "3fe738b99942f9d6f2aa758d403806a6c7371f9e0ef50328c008a15f74730ca4",
                execution_events_sha256:
                    "c8975d52b5c042be7c222610c5b437c0b9375a47c429b05ff256dc0bb8b176f9",
                ledger_checkpoint_digest:
                    "16be4c78292d3142f310e7dd217ba9efaadeb49824fee39dce0d51835de1d221",
            },
        ],
    ),
    (
        "binance_usdm/binance_calm_solusdt_20261205_0005.ndjson.gz",
        [
            L2GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 11_973,
                event_count: 11_973,
                order_count: 7,
                fill_count: 1,
                cancel_count: 2,
                in_view_anchors: 5,
                flicker_filtered: 24,
                passive_book_cross_fills: 1,
                trades_first_dedup: 4,
                bbo_trace_sha256:
                    "428e88c061d8411c38e5987b4f4a3cf83250883ff115b3a7cfae8b8cc81dc6a2",
                execution_events_sha256:
                    "e3ab8e6dec532009f1364910d3c730e156ff0d954b96da688972e48bdb011802",
                ledger_checkpoint_digest:
                    "6da6b32024f98c84f58dd08c5fe06b012ad0ac031eae090c05eac9503a1cf9ce",
            },
            L2GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 11_973,
                event_count: 11_973,
                order_count: 7,
                fill_count: 1,
                cancel_count: 2,
                in_view_anchors: 5,
                flicker_filtered: 24,
                passive_book_cross_fills: 1,
                trades_first_dedup: 4,
                bbo_trace_sha256:
                    "3945c99aa6e5c388c18a475a4bd2e91beabd236082afae29442ba380cfb024de",
                execution_events_sha256:
                    "f9b29aac81a76eefdfe8be810ea624d7274ef02db74894700c8e8c0682a04403",
                ledger_checkpoint_digest:
                    "5d5bcda1950381778affeebb5bc2e9d0950728370bd69da68228f4b674d9448c",
            },
        ],
    ),
    (
        "bybit_linear/bybit_burst_strkusdt_20261206_0204.ndjson.gz",
        [
            L2GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 839,
                event_count: 2_772,
                order_count: 7,
                fill_count: 6,
                cancel_count: 2,
                in_view_anchors: 7,
                flicker_filtered: 1,
                passive_book_cross_fills: 0,
                trades_first_dedup: 0,
                bbo_trace_sha256:
                    "3d951d14c3d49e1d9e53421cc7a19fec0c8bb95b7aa49ebc51aaa567b854697e",
                execution_events_sha256:
                    "bc5161fe7ee39d52da9db4a1bd4bddf7dc577791f9d61282b93f39de0adbb62e",
                ledger_checkpoint_digest:
                    "a43ab76e92f9e97934e5408ec70293b0bfeeaff2ea563c8970742b28c417ddea",
            },
            L2GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 839,
                event_count: 2_772,
                order_count: 7,
                fill_count: 6,
                cancel_count: 2,
                in_view_anchors: 7,
                flicker_filtered: 1,
                passive_book_cross_fills: 0,
                trades_first_dedup: 0,
                bbo_trace_sha256:
                    "5768796a2e6188d5b62c17abd45b6583daa4c7afe20c474dbc42e7ef1f8b3cb1",
                execution_events_sha256:
                    "dfa6c8765c866f4e6f48ca942e2e98126f4efda32425be67337a366189275d6b",
                ledger_checkpoint_digest:
                    "54f519d7fb152b1dcd103f14fa51788c8a3b6d090a106d6d1a829d6336620aed",
            },
        ],
    ),
    (
        "binance_usdm/binance_burst_strkusdt_20261206_0204.ndjson.gz",
        [
            L2GoldenClockLock {
                clock: ReplayClockSource::Receive,
                frame_count: 9_432,
                event_count: 9_432,
                order_count: 7,
                fill_count: 4,
                cancel_count: 2,
                in_view_anchors: 4,
                flicker_filtered: 1,
                passive_book_cross_fills: 4,
                trades_first_dedup: 0,
                bbo_trace_sha256:
                    "715c2fe64645aa5966c471b9215e3f32f46db00dc25588d466dbf36f0bacfe7c",
                execution_events_sha256:
                    "6ce2d13f1e5f4201e306dfa3396f73ccaa0c8be82c80c1dcfab535e08550b607",
                ledger_checkpoint_digest:
                    "a82adedb919d72f39bc4576f52d7f7b39d015dd4fd2137f8f5e6f1700d980d8b",
            },
            L2GoldenClockLock {
                clock: ReplayClockSource::Venue,
                frame_count: 9_432,
                event_count: 9_432,
                order_count: 7,
                fill_count: 4,
                cancel_count: 2,
                in_view_anchors: 4,
                flicker_filtered: 1,
                passive_book_cross_fills: 4,
                trades_first_dedup: 0,
                bbo_trace_sha256:
                    "ab6b56fdde6567c7e0502b034aa8d04c9275a276d6eabc64c229f031fb90aecc",
                execution_events_sha256:
                    "743c58f42f463c7b0babfee26bb20c4f060e2405c5f4b1cd9f328f65f8a29296",
                ledger_checkpoint_digest:
                    "a8b9daa5504606a5d23cc8ea9d56581f1d6203436a031910a4c8aa52c438ac97",
            },
        ],
    ),
];

#[test]
fn golden_l2_queue_real_tape_replay_all_four_fixtures_and_power_prob_coexistence() {
    let mut total_flicker_filtered: u64 = 0;
    let mut total_in_view_anchors: u64 = 0;

    for (idx, spec) in GOLDEN_FIXTURES.iter().enumerate() {
        let (locked_rel, locks) = &L2_GOLDEN_LOCKS[idx];
        assert_eq!(*locked_rel, spec.rel_path);
        let path = fixture_path(spec.rel_path);
        for lock in locks {
            let clock_source = lock.clock;
            let mut qty_steps = HashMap::new();
            qty_steps.insert(Symbol::new(spec.symbol), dec(spec.lot));

            let mut sim_cfg =
                SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
                    fill_delay_ms: 5,
                    cancel_delay_ms: 5,
                    modify_delay_ms: Some(5),
                    response_latency_ms: 2,
                    fill_delta_vs_md_ms: 0,
                    clock_mode: ClockMode::VirtualEventTime,
                    replay_clock: clock_source,
                    fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
                    symbol_qty_steps: qty_steps.clone(),
                    ..Default::default()
                });
            sim_cfg.clock_mode = ClockMode::VirtualEventTime;
            sim_cfg.replay_clock = clock_source;

            let cfg = ReplayConfig::new(spec.venue, clock_source)
                .with_simulator_config(sim_cfg)
                .with_precision(Symbol::new(spec.symbol), precision_for(spec.tick, spec.lot))
                .with_max_allowed_ts_us(HOLDOUT_CUTOFF_US);

            let ends_1 = Arc::new(Mutex::new(0_u64));
            let strat_1 = Box::new(L2QueueProbeStrategy::new(
                spec.venue,
                spec.symbol,
                dec(spec.tick),
                dec(spec.order_qty),
                Arc::clone(&ends_1),
            ));
            let run1 =
                ReplayDriver::run_tape_file(cfg.clone(), &path, strat_1).unwrap_or_else(|e| {
                    panic!(
                        "L2Queue run1 failed for {} ({clock_source:?}): {e}",
                        spec.rel_path
                    )
                });

            let ends_2 = Arc::new(Mutex::new(0_u64));
            let strat_2 = Box::new(L2QueueProbeStrategy::new(
                spec.venue,
                spec.symbol,
                dec(spec.tick),
                dec(spec.order_qty),
                Arc::clone(&ends_2),
            ));
            let run2 = ReplayDriver::run_tape_file(cfg, &path, strat_2).unwrap_or_else(|e| {
                panic!(
                    "L2Queue run2 failed for {} ({clock_source:?}): {e}",
                    spec.rel_path
                )
            });

            assert_eq!(
                run1, run2,
                "L2Queue bit-exact determinism violated for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(run1.fixture_sha256, spec.expected_sha256);
            assert_eq!(run1.frame_count, lock.frame_count);
            assert_eq!(run1.event_count, lock.event_count);
            assert_eq!(run1.order_count, lock.order_count);
            assert_eq!(run1.fill_count, lock.fill_count);
            assert_eq!(run1.cancel_count, lock.cancel_count);
            assert_eq!(run1.crossed_frames, 0);
            if spec.is_bybit {
                assert_eq!(run1.gapped_frames, 0);
            }
            assert_eq!(run1.packet_end_count, run1.frame_count);
            assert_eq!(*ends_1.lock().expect("lock"), run1.frame_count);
            assert_eq!(
                run1.bbo_trace_sha256, lock.bbo_trace_sha256,
                "pinned L2Queue bbo digest for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(
                run1.execution_events_sha256, lock.execution_events_sha256,
                "pinned L2Queue exec digest for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(
                run1.ledger_checkpoint_digest, lock.ledger_checkpoint_digest,
                "pinned L2Queue ledger digest for {} ({clock_source:?})",
                spec.rel_path
            );
            assert_eq!(
                run1.l2_queue_telemetry.l2_in_view_anchors_count,
                lock.in_view_anchors
            );
            assert_eq!(
                run1.l2_queue_telemetry.l2_flicker_cancels_filtered_count,
                lock.flicker_filtered
            );
            assert_eq!(
                run1.l2_queue_telemetry.l2_passive_book_cross_fills_count,
                lock.passive_book_cross_fills
            );
            assert_eq!(
                run1.l2_queue_telemetry.l2_trades_first_dedup_count,
                lock.trades_first_dedup
            );

            total_flicker_filtered += run1.l2_queue_telemetry.l2_flicker_cancels_filtered_count;
            total_in_view_anchors += run1.l2_queue_telemetry.l2_in_view_anchors_count;

            // Side-by-side PowerProbPartial coexistence proof (bit-exact repeatability, zero L2 stats).
            let mut pp_sim_cfg =
                SimulatedExecutionConfig::from_trade_through(TradeThroughPaperConfig {
                    fill_delay_ms: 5,
                    cancel_delay_ms: 5,
                    modify_delay_ms: Some(5),
                    response_latency_ms: 2,
                    fill_delta_vs_md_ms: 0,
                    clock_mode: ClockMode::VirtualEventTime,
                    replay_clock: clock_source,
                    fill_model: TradeThroughFillModel::rsi_r11_power_prob(),
                    symbol_qty_steps: qty_steps,
                    ..Default::default()
                });
            pp_sim_cfg.clock_mode = ClockMode::VirtualEventTime;
            pp_sim_cfg.replay_clock = clock_source;
            let pp_cfg = ReplayConfig::new(spec.venue, clock_source)
                .with_simulator_config(pp_sim_cfg)
                .with_precision(Symbol::new(spec.symbol), precision_for(spec.tick, spec.lot))
                .with_max_allowed_ts_us(HOLDOUT_CUTOFF_US);
            let pp1 = ReplayDriver::run_tape_file(
                pp_cfg.clone(),
                &path,
                Box::new(L2QueueProbeStrategy::new(
                    spec.venue,
                    spec.symbol,
                    dec(spec.tick),
                    dec(spec.order_qty),
                    Arc::new(Mutex::new(0)),
                )),
            )
            .expect("PowerProbPartial run1");
            let pp2 = ReplayDriver::run_tape_file(
                pp_cfg,
                &path,
                Box::new(L2QueueProbeStrategy::new(
                    spec.venue,
                    spec.symbol,
                    dec(spec.tick),
                    dec(spec.order_qty),
                    Arc::new(Mutex::new(0)),
                )),
            )
            .expect("PowerProbPartial run2");
            assert_eq!(pp1, pp2);
            assert_eq!(pp1.bbo_trace_sha256, run1.bbo_trace_sha256);
            assert_eq!(pp1.l2_queue_telemetry.l2_in_view_anchors_count, 0);
        }
    }

    assert!(
        total_in_view_anchors > 0,
        "L2Queue must exercise real InView depth anchoring on Dec 5-6 tapes"
    );
    assert!(
        total_flicker_filtered > 0,
        "L2Queue must exercise real flicker-cancel filtering on Dec 5-6 tapes"
    );
}

fn synthetic_ts(ts_us: Timestamp) -> MarketDataTimestamps {
    MarketDataTimestamps {
        exchange_event: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_publish: Some(ExchangeEventTimestamp::new(ts_us)),
        exchange_trade: None,
        local_receive: Some(LocalReceiveTimestamp::new(ts_us)),
    }
}

fn make_snapshot_levels(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq: u64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    is_synthetic: bool,
) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: bids
            .iter()
            .map(|(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        asks: asks
            .iter()
            .map(|(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        sequence: seq,
        source_venue: Some(venue),
        timestamps: synthetic_ts(ts_us),
        provider_identity: None,
        is_synthetic,
    })
}

fn make_update_levels(
    venue: VenueId,
    symbol: &str,
    ts_us: Timestamp,
    seq_range: (Option<u64>, u64),
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    is_synthetic: bool,
) -> MarketEvent {
    let (first_seq, seq) = seq_range;
    MarketEvent::Update(BookUpdate {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        bids: bids
            .iter()
            .map(|(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        asks: asks
            .iter()
            .map(|(p, q)| BookLevel {
                price: Price(dec(p)),
                quantity: Quantity(dec(q)),
            })
            .collect(),
        sequence: seq,
        first_sequence: first_seq,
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
    px: &str,
    qty: &str,
    side: Side,
    id: &str,
) -> MarketEvent {
    MarketEvent::Trade(Trade {
        symbol: Symbol::new(symbol),
        timestamp: ts_us,
        price: Price(dec(px)),
        quantity: Quantity(dec(qty)),
        side,
        trade_id: id.to_string(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(ts_us),
        aggregate: None,
    })
}

fn make_envelope(
    venue: VenueId,
    symbol: &str,
    side: Side,
    px_qty: (&str, &str),
    tif: TimeInForce,
    reduce_only: bool,
    cid: &str,
) -> OrderIntentEnvelope {
    let (price, qty) = px_qty;
    let mut env = OrderIntentEnvelope::new(
        make_limit_intent(
            venue,
            symbol,
            side,
            Price(dec(price)),
            dec(qty),
            tif,
            "test",
        ),
        OrderIntentLifecycle::default(),
    )
    .with_client_order_id(cid)
    .with_account_id(AccountId("acct".to_string()));
    env.lifecycle.reduce_only = reduce_only;
    env
}

#[test]
fn l2_queue_symbol_burst_state_composition_and_dirty_print_fail_closed() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    let tt_cfg = TradeThroughPaperConfig {
        fill_delay_ms: 10,
        cancel_delay_ms: 10,
        modify_delay_ms: Some(10),
        response_latency_ms: 0,
        fill_delta_vs_md_ms: 0,
        clock_mode: ClockMode::VirtualEventTime,
        replay_clock: ReplayClockSource::Receive,
        fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
        burst_trade_rate_per_sec: 3,
        burst_extra_delay_ms: 100,
        ..Default::default()
    };
    let mut sim = SimulatedExecutionClient::try_with_trade_through_virtual(venue, tt_cfg)
        .expect("valid L2Queue virtual sim");

    sim.on_market_event_virtual(
        &make_snapshot_levels(venue, sym, t0, 1, &[("100", "20")], &[("101", "20")], false),
        t0,
    )
    .unwrap();

    // Dirty prints (price <= 0 or qty <= 0) must NOT trigger burst trade rate!
    for i in 0..5 {
        sim.on_market_event_virtual(
            &make_trade(
                venue,
                sym,
                t0 + 1_000 + i * 100,
                "0",
                "5",
                Side::Sell,
                "dirty_px",
            ),
            t0 + 1_000 + i * 100,
        )
        .unwrap();
        sim.on_market_event_virtual(
            &make_trade(
                venue,
                sym,
                t0 + 2_000 + i * 100,
                "99",
                "0",
                Side::Sell,
                "dirty_qty",
            ),
            t0 + 2_000 + i * 100,
        )
        .unwrap();
    }
    assert_eq!(
        sim.burst_extra_delay_ms_virtual(&Symbol::new(sym), t0 + 3_000),
        0
    );

    // 3 real trades within 1s trigger burst_extra_delay_ms = 100ms!
    for i in 0..3 {
        sim.on_market_event_virtual(
            &make_trade(
                venue,
                sym,
                t0 + 5_000 + i * 1_000,
                "100.5",
                "1",
                Side::Buy,
                &format!("real_{i}"),
            ),
            t0 + 5_000 + i * 1_000,
        )
        .unwrap();
    }
    assert_eq!(
        sim.burst_extra_delay_ms_virtual(&Symbol::new(sym), t0 + 8_000),
        100
    );

    // Place Buy@100 under burst -> eligible_at = t0 + 8ms + (10 + 100)ms = t0 + 118ms!
    let oid = sim
        .place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Buy,
                ("100", "2"),
                TimeInForce::PostOnly,
                false,
                "b1",
            ),
            t0 + 8_000,
        )
        .unwrap();
    let _ = sim.drain_due_events(t0 + 8_000);
    assert_eq!(sim.telemetry_snapshot().burst_latency_applied_count, 1);

    // At +50ms (< 118ms), crossing trade at 99 does NOT fill because order is still in flight!
    sim.on_market_event_virtual(
        &make_trade(
            venue,
            sym,
            t0 + 50_000,
            "99",
            "5",
            Side::Sell,
            "early_cross",
        ),
        t0 + 50_000,
    )
    .unwrap();
    assert!(sim.drain_due_events(t0 + 50_000).is_empty());

    // At +118ms, order activates (OrderAck).
    sim.advance_virtual_deadlines_up_to(t0 + 118_000).unwrap();
    let ack_evs = sim.drain_due_events(t0 + 118_000);
    assert!(matches!(
        ack_evs.as_slice(),
        [ExecutionEvent::OrderAck { order_id, .. }] if *order_id == oid
    ));

    // Request cancel at +120ms under burst -> cancel_effective_at = +120 + 110 = +230ms!
    sim.cancel_order_virtual(&oid, t0 + 120_000).unwrap();
    assert_eq!(sim.telemetry_snapshot().burst_latency_applied_count, 2);
    // At +150ms (< +230ms), strict trade-through at 99 fills during cancel race!
    sim.on_market_event_virtual(
        &make_trade(
            venue,
            sym,
            t0 + 150_000,
            "99",
            "10",
            Side::Sell,
            "race_cross",
        ),
        t0 + 150_000,
    )
    .unwrap();
    let fill_evs = sim.drain_due_events(t0 + 150_000);
    assert!(fill_evs
        .iter()
        .any(|e| matches!(e, ExecutionEvent::Fill { order_id, quantity, .. } if *order_id == oid && quantity.0 == dec("2"))));
    assert_eq!(sim.telemetry_snapshot().cancel_race_fill_count, 1);
}

#[tokio::test]
async fn l2_queue_wall_clock_paper_mode_e2e_queue_flicker_cross_and_synthetic_bypass() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = Symbol::new("SOLUSDT");
    let mut qty_steps = HashMap::new();
    qty_steps.insert(sym.clone(), dec("0.1"));

    let cfg = TradeThroughPaperConfig {
        fill_delay_ms: 50,
        cancel_delay_ms: 50,
        fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
        symbol_qty_steps: qty_steps,
        ..Default::default()
    };
    let mut client = SimulatedExecutionClient::with_trade_through_paper(venue, cfg);

    let make_view =
        |bids: &[(&str, &str)], asks: &[(&str, &str)], seq: u64, synth: bool, ts: u64| {
            let mut book = TopNSnapshot::new(sym.clone(), 20);
            book.sequence = seq;
            book.generation = 1;
            book.local_receive = Some(LocalReceiveTimestamp::new(ts));
            book.is_synthetic = synth;
            for (p, q) in bids {
                book.bid_prices.push(Price(dec(p)));
                book.bid_quantities.push(Quantity(dec(q)));
            }
            for (p, q) in asks {
                book.ask_prices.push(Price(dec(p)));
                book.ask_quantities.push(Quantity(dec(q)));
            }
            MarketView {
                orderbooks: [(VenueSymbol::new(venue, sym.clone()), Arc::new(book))]
                    .into_iter()
                    .collect(),
                arbitrage_opportunities: vec![],
                timestamp: ts,
                version: seq,
            }
        };

    let now = hft_core::now_micros();
    let view0 = make_view(
        &[("100", "20"), ("99", "30")],
        &[("101", "10")],
        1,
        false,
        now,
    );
    let pub_view = Arc::new(snapshot::ArcSwapPublisher::new(view0.clone()));
    assert!(client.bind_market_reader(pub_view));
    client.connect().await.unwrap();
    let mut stream = client.execution_stream().await.unwrap();

    // Place Buy@100 qty=2.0 (InView, ahead=20) and deep OutOfView Buy@95 qty=1.0!
    let t0 = Instant::now();
    let oid_top = client
        .place_order(make_limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            Price(dec("100")),
            dec("2.0"),
            TimeInForce::PostOnly,
            "wall-l2",
        ))
        .await
        .unwrap();
    let oid_deep = client
        .place_order(make_limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            Price(dec("95")),
            dec("1.0"),
            TimeInForce::PostOnly,
            "wall-l2",
        ))
        .await
        .unwrap();
    // Disconnect background task to drive WallClock ticks deterministically.
    client.disconnect().await.unwrap();
    let mut drain = || {
        use futures::FutureExt;
        use futures::StreamExt;
        let mut out = Vec::new();
        while let Some(Some(Ok(ev))) = stream.next().now_or_never() {
            out.push(ev);
        }
        out
    };
    let _ = drain();

    // Activate both orders at +60ms.
    client
        .tick_at(&view0, t0 + Duration::from_millis(60), now + 60_000)
        .await
        .unwrap();
    let acks = drain();
    assert_eq!(acks.len(), 2);
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_in_view_anchors_count,
        1
    );

    // Join +10 behind at 100 -> level=30, then flicker cancel -10 -> level=20 (filtered, ahead stays 20!).
    let view_join = make_view(
        &[("100", "30"), ("99", "30")],
        &[("101", "10")],
        2,
        false,
        now + 70_000,
    );
    client
        .tick_at(&view_join, t0 + Duration::from_millis(70), now + 70_000)
        .await
        .unwrap();
    let view_flicker = make_view(
        &[("100", "20"), ("99", "30")],
        &[("101", "10")],
        3,
        false,
        now + 80_000,
    );
    client
        .tick_at(&view_flicker, t0 + Duration::from_millis(80), now + 80_000)
        .await
        .unwrap();
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_flicker_cancels_filtered_count,
        1
    );

    // Hard is_synthetic == true bypass: strict cross on synthetic book must NOT fill!
    let view_synth = make_view(&[("90", "10")], &[("91", "10")], 4, true, now + 90_000);
    client
        .tick_at(&view_synth, t0 + Duration::from_millis(90), now + 90_000)
        .await
        .unwrap();
    assert!(drain().is_empty());

    // At-price trade of 20.5 at 100: consumes ahead=20, partial fills 0.5 ($50 >= $5)!
    let trade_partial = Trade {
        symbol: sym.clone(),
        timestamp: now + 100_000,
        price: Price(dec("100")),
        quantity: Quantity(dec("20.5")),
        side: Side::Sell,
        trade_id: "w1".into(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(now + 100_000),
        aggregate: None,
    };
    client
        .process_trade_at(
            &trade_partial,
            &view_flicker,
            t0 + Duration::from_millis(100),
            now + 100_000,
        )
        .await
        .unwrap();
    let evs_partial = drain();
    assert!(evs_partial.iter().any(|e| matches!(
        e,
        ExecutionEvent::Fill { order_id, quantity, .. } if *order_id == oid_top && quantity.0 == dec("0.5")
    )));
    assert_eq!(client.telemetry_snapshot().partial_fill_count, 1);

    // Passive book-cross (best_ask=99.9 < 100) fills remaining 1.5 of oid_top without a trade!
    let view_cross = make_view(
        &[("99.8", "10")],
        &[("99.9", "10")],
        5,
        false,
        now + 110_000,
    );
    client
        .tick_at(&view_cross, t0 + Duration::from_millis(110), now + 110_000)
        .await
        .unwrap();
    let evs_cross = drain();
    assert!(evs_cross.iter().any(|e| matches!(
        e,
        ExecutionEvent::Fill { order_id, quantity, .. } if *order_id == oid_top && quantity.0 == dec("1.5")
    )));
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_passive_book_cross_fills_count,
        1
    );

    // Deep OutOfView Buy@95 touched by trade at 95 (qty=5): fallback anchors >= $2,000 (~21.05 qty),
    // so qty=5 does NOT fill! Then canceling records missed_touch_queue_count == 1!
    let trade_deep = Trade {
        symbol: sym.clone(),
        timestamp: now + 120_000,
        price: Price(dec("95")),
        quantity: Quantity(dec("5")),
        side: Side::Sell,
        trade_id: "w_deep".into(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(now + 120_000),
        aggregate: None,
    };
    client
        .process_trade_at(
            &trade_deep,
            &view_cross,
            t0 + Duration::from_millis(120),
            now + 120_000,
        )
        .await
        .unwrap();
    assert!(
        drain().is_empty(),
        "OutOfView fallback must prevent zero-ahead instant fill"
    );
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_out_of_view_fallback_anchors_count,
        1
    );
    client.cancel_order(&oid_deep).await.unwrap();
    client
        .tick_at(
            &view_cross,
            Instant::now() + Duration::from_millis(100),
            now + 250_000,
        )
        .await
        .unwrap();
    let _ = drain();
    assert_eq!(client.telemetry_snapshot().missed_touch_queue_count, 1);
}

#[test]
fn r2_p2_1_stale_seq_update_and_gap_clear_book_budget_in_virtual_mode() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // Part A: Stale-seq Update arriving 1 hour after last snapshot must NOT refresh book_observed_at.
    {
        let cfg = SimulatedExecutionConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            submit_latency_ms: 0,
            cancel_latency_ms: 0,
            modify_latency_ms: 0,
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            trade_through: None,
        };
        let mut sim = SimulatedExecutionClient::try_new_virtual(venue, cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0,
                11,
                &[("100", "10")],
                &[("101", "10")],
                false,
            ),
            t0,
        )
        .unwrap();
        let t_late = t0 + 3_600_000_000; // +1 hour
                                         // Stale sequence 10 < expected 12 is dropped by AggregationEngine -> must NOT refresh staleness!
        sim.on_market_event_virtual(
            &make_update_levels(
                venue,
                sym,
                t_late,
                (Some(10), 10),
                &[("100", "12")],
                &[],
                false,
            ),
            t_late,
        )
        .unwrap();
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Buy,
                ("101", "1"),
                TimeInForce::IOC,
                false,
                "stale_ioc",
            ),
            t_late,
        )
        .unwrap();
        assert_eq!(
            sim.simulated_position_virtual(&Symbol::new(sym)),
            Decimal::ZERO,
            "[R2-P2-1a] stale-seq update must not refresh book_observed_at"
        );
    }

    // Part B: Sequence gap emitting Disconnect must clear BookBudget so in-flight IOC does NOT fill.
    {
        let cfg = SimulatedExecutionConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            submit_latency_ms: 1,
            cancel_latency_ms: 0,
            modify_latency_ms: 0,
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            trade_through: None,
        };
        let mut sim = SimulatedExecutionClient::try_new_virtual(venue, cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0,
                10,
                &[("100", "10")],
                &[("101", "10")],
                false,
            ),
            t0,
        )
        .unwrap();
        // Place IOC Buy@101 at t0 -> activates at t0 + 1_000 us.
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Buy,
                ("101", "1"),
                TimeInForce::IOC,
                false,
                "gap_ioc",
            ),
            t0,
        )
        .unwrap();
        // Sequence gap at t0 + 500 us (expected 11, got 12..12) emits Disconnect -> clears BookBudget!
        sim.on_market_event_virtual(
            &make_update_levels(
                venue,
                sym,
                t0 + 500,
                (Some(12), 12),
                &[("100", "10")],
                &[],
                false,
            ),
            t0 + 500,
        )
        .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 1_000).unwrap();
        assert_eq!(
            sim.simulated_position_virtual(&Symbol::new(sym)),
            Decimal::ZERO,
            "[R2-P2-1b] sequence gap must clear BookBudget before in-flight IOC activates"
        );
    }
}

#[test]
fn r2_p2_2_positive_fill_delta_resting_reduce_only_reject_never_overtakes_fill() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // Verify across both FifoPartial and L2Queue under fill_delta_vs_md_ms = +50ms.
    for (is_l2, fill_model) in [
        (
            false,
            TradeThroughFillModel::FifoPartial {
                queue_ahead_usd: Decimal::ZERO,
            },
        ),
        (
            true,
            TradeThroughFillModel::L2Queue(L2QueueConfig {
                min_partial_notional_usd: Decimal::ZERO,
                ..Default::default()
            }),
        ),
    ] {
        let tt_cfg = TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 10,
            fill_delta_vs_md_ms: 50,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model,
            ..Default::default()
        };
        let mut sim =
            SimulatedExecutionClient::try_with_trade_through_virtual(venue, tt_cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0,
                1,
                &[("100", "10")],
                &[("101", "10"), ("102", "1")],
                false,
            ),
            t0,
        )
        .unwrap();
        // Establish long position = 2.0 via IOC Buy@101 at t0 (eligible +5ms, fill visible +65ms).
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Buy,
                ("101", "2"),
                TimeInForce::IOC,
                false,
                "open_long",
            ),
            t0,
        )
        .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 5_000).unwrap();
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("2"));

        // Place resting reduce_only Sell@102 qty=2 at t0 + 10ms (activates +15ms).
        let ro_id = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Sell,
                    ("102", "2"),
                    TimeInForce::GTC,
                    true,
                    "ro_tp",
                ),
                t0 + 10_000,
            )
            .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 15_000).unwrap();
        let _ = sim.drain_due_events(t0 + 100_000);

        // Partial fill of ~1.0 on ro_id at t0 + 20ms -> Fill visible at t0 + 20ms + 50ms + 10ms = +80ms!
        // - For L2Queue: level 102 has ahead=1 -> trade at 102 qty=2 fills exactly 1.0, leaving 1.0!
        // - For FifoPartial: strict trade-through at 102.01 qty=1 fills ~1.000098, leaving ~0.9999!
        let (part_px, part_qty) = if is_l2 { ("102", "2") } else { ("102.01", "1") };
        sim.on_market_event_virtual(
            &make_trade(
                venue,
                sym,
                t0 + 20_000,
                part_px,
                part_qty,
                Side::Buy,
                "t_part",
            ),
            t0 + 20_000,
        )
        .unwrap();
        let rem_pos = sim.simulated_position_virtual(&Symbol::new(sym));
        assert!(rem_pos > Decimal::ZERO && rem_pos < dec("2"));

        // Flatten remaining long position externally via IOC Sell@100 at t0 + 22ms (activates +27ms).
        let rem_str = rem_pos.to_string();
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Sell,
                ("100", rem_str.as_str()),
                TimeInForce::IOC,
                false,
                "flatten",
            ),
            t0 + 22_000,
        )
        .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 27_000).unwrap();
        assert_eq!(
            sim.simulated_position_virtual(&Symbol::new(sym)),
            Decimal::ZERO
        );

        // Next trade hits resting reduce_only ro_id at t0 + 30ms -> OrderReject must NOT overtake Fill (+80ms)!
        sim.on_market_event_virtual(
            &make_trade(venue, sym, t0 + 30_000, "103", "5", Side::Buy, "t_reject"),
            t0 + 30_000,
        )
        .unwrap();
        let all_events = sim.drain_due_events(t0 + 200_000);
        let fill_pos = all_events
            .iter()
            .position(|e| matches!(e, ExecutionEvent::Fill { order_id, .. } if *order_id == ro_id))
            .expect("ro_id partial Fill present");
        let rej_pos = all_events
            .iter()
            .position(
                |e| matches!(e, ExecutionEvent::OrderReject { order_id, .. } if *order_id == ro_id),
            )
            .expect("ro_id OrderReject present");
        let fill_ts = match &all_events[fill_pos] {
            ExecutionEvent::Fill { timestamp, .. } => *timestamp,
            _ => unreachable!(),
        };
        let rej_ts = match &all_events[rej_pos] {
            ExecutionEvent::OrderReject { timestamp, .. } => *timestamp,
            _ => unreachable!(),
        };
        assert!(
            rej_ts >= fill_ts && fill_pos < rej_pos,
            "[R2-P2-2] OrderReject ({rej_ts} @ idx {rej_pos}) must never overtake Fill ({fill_ts} @ idx {fill_pos}): {all_events:?}"
        );
    }

    // Also verify DisplayedBook resting reduce_only partial fill + flatten -> reject clamp!
    {
        let cfg = SimulatedExecutionConfig {
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            submit_latency_ms: 5,
            cancel_latency_ms: 5,
            modify_latency_ms: 5,
            response_latency_ms: 10,
            fill_delta_vs_md_ms: 50,
            trade_through: None,
        };
        let mut sim = SimulatedExecutionClient::try_new_virtual(venue, cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(venue, sym, t0, 1, &[("100", "10")], &[("101", "10")], false),
            t0,
        )
        .unwrap();
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Buy,
                ("101", "2"),
                TimeInForce::IOC,
                false,
                "db_open",
            ),
            t0,
        )
        .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 5_000).unwrap();
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("2"));

        // Place resting GTC reduce_only Sell@102 qty=2 at t0 + 10ms (activates +15ms).
        let ro_id = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Sell,
                    ("102", "2"),
                    TimeInForce::GTC,
                    true,
                    "db_ro",
                ),
                t0 + 10_000,
            )
            .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 15_000).unwrap();
        let _ = sim.drain_due_events(t0 + 100_000);

        // Book moves bid to 102 with qty=1 -> partial fill of 1.0 on ro_id visible at +80ms.
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0 + 20_000,
                2,
                &[("102", "1")],
                &[("103", "10")],
                false,
            ),
            t0 + 20_000,
        )
        .unwrap();
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("1"));

        // External IOC Sell@100 qty=1 flattens position at +27ms.
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0 + 22_000,
                3,
                &[("100", "10")],
                &[("101", "10")],
                false,
            ),
            t0 + 22_000,
        )
        .unwrap();
        sim.place_order_virtual(
            &make_envelope(
                venue,
                sym,
                Side::Sell,
                ("100", "1"),
                TimeInForce::IOC,
                false,
                "db_flat",
            ),
            t0 + 22_000,
        )
        .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 27_000).unwrap();
        assert_eq!(
            sim.simulated_position_virtual(&Symbol::new(sym)),
            Decimal::ZERO
        );

        // Next book event at +30ms rejects remaining ro_id -> must NOT overtake Fill (+80ms)!
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0 + 30_000,
                4,
                &[("100", "10")],
                &[("101", "10")],
                false,
            ),
            t0 + 30_000,
        )
        .unwrap();
        let all_events = sim.drain_due_events(t0 + 200_000);
        let fill_pos = all_events
            .iter()
            .position(|e| matches!(e, ExecutionEvent::Fill { order_id, .. } if *order_id == ro_id))
            .expect("db_ro partial Fill present");
        let rej_pos = all_events
            .iter()
            .position(
                |e| matches!(e, ExecutionEvent::OrderReject { order_id, .. } if *order_id == ro_id),
            )
            .expect("db_ro OrderReject present");
        assert!(
            fill_pos < rej_pos,
            "[R2-P2-2] DisplayedBook OrderReject overtook Fill: {all_events:?}"
        );
    }
}

fn make_paper_venue(
    name: &str,
    venue_type: VenueType,
    inst_type: &str,
    symbol: &str,
    execution_config_yaml: &str,
) -> VenueConfig {
    VenueConfig {
        name: name.to_string(),
        account_id: Some(format!("{name}_acct")),
        venue_type,
        ws_public: None,
        ws_private: None,
        rest: None,
        api_key: None,
        secret: None,
        passphrase: None,
        secret_ref_api_key: None,
        secret_ref_secret: None,
        secret_ref_passphrase: None,
        execution_mode: Some("Paper".to_string()),
        capabilities: VenueCapabilities::default(),
        inst_type: Some(inst_type.to_string()),
        simulate_execution: true,
        symbol_catalog: vec![InstrumentId::new(symbol)],
        data_config: None,
        execution_config: Some(
            serde_yaml::from_str(execution_config_yaml).expect("valid outer YAML"),
        ),
    }
}

#[test]
fn p1_2_invalid_l2_queue_yaml_fails_closed_without_book_budget_fallback() {
    // Bybit Linear: invalid L2QueueConfig (cancel_exponent < 1.0) and malformed trade_through YAML
    // must fail closed (zero execution clients registered, NO BookBudget fallback).
    for bad_yaml in [
        "trade_through:\n  fill_model:\n    kind: l2_queue\n    cancel_exponent: 0.5\n",
        "trade_through:\n  fill_model:\n    kind: does_not_exist\n",
        "trade_through: \"not_a_mapping\"\n",
    ] {
        let mut bybit_cfg = SystemConfig::default();
        bybit_cfg.venues.push(make_paper_venue(
            "bybit-linear-bad",
            VenueType::Bybit,
            "linear",
            "SOLUSDT@BYBIT_LINEAR",
            bad_yaml,
        ));
        let bybit_err = SystemBuilder::new(bybit_cfg)
            .auto_register_adapters_strict()
            .err()
            .expect("invalid Bybit trade_through YAML must fail closed");
        assert!(
            bybit_err
                .to_string()
                .contains("configured 1 venues but registered 0 execution clients"),
            "unexpected Bybit error: {bybit_err}"
        );

        let binance_yaml = format!("market: usdm\n{bad_yaml}");
        let mut binance_cfg = SystemConfig::default();
        binance_cfg.venues.push(make_paper_venue(
            "binance-usdm-bad",
            VenueType::Binance,
            "usdm",
            "SOLUSDT@BINANCE_FUTURES",
            &binance_yaml,
        ));
        let binance_err = SystemBuilder::new(binance_cfg)
            .auto_register_adapters_strict()
            .err()
            .expect("invalid Binance trade_through YAML must fail closed");
        assert!(
            binance_err
                .to_string()
                .contains("configured 1 venues but registered 0 execution clients"),
            "unexpected Binance error: {binance_err}"
        );
    }

    // Control: valid L2Queue YAML registers cleanly on both Bybit Linear and Binance USD-M.
    let mut valid_bybit = SystemConfig::default();
    valid_bybit.venues.push(make_paper_venue(
        "bybit-linear-ok",
        VenueType::Bybit,
        "linear",
        "SOLUSDT@BYBIT_LINEAR",
        "trade_through:\n  fill_model:\n    kind: l2_queue\n",
    ));
    assert!(
        SystemBuilder::new(valid_bybit)
            .auto_register_adapters_strict()
            .is_ok(),
        "valid Bybit L2Queue YAML must succeed"
    );

    let mut valid_binance = SystemConfig::default();
    valid_binance.venues.push(make_paper_venue(
        "binance-usdm-ok",
        VenueType::Binance,
        "usdm",
        "SOLUSDT@BINANCE_FUTURES",
        "market: usdm\ntrade_through:\n  fill_model:\n    kind: l2_queue\n",
    ));
    assert!(
        SystemBuilder::new(valid_binance)
            .auto_register_adapters_strict()
            .is_ok(),
        "valid Binance L2Queue YAML must succeed"
    );
}

#[test]
fn l2_queue_shared_fifo_budget_conserves_trade_and_exact_lock_volume_virtual() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = "SOLUSDT";
    let t0: Timestamp = 1_796_429_100_000_000;

    // Part A: Two Buy@100 qty=1 behind public Buy@100 qty=10 receiving Sell 11@100
    // fill total qty=1 (Order A fills 1, Order B fills 0 with ahead=0).
    {
        let tt_cfg = TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
            ..Default::default()
        };
        let mut sim =
            SimulatedExecutionClient::try_with_trade_through_virtual(venue, tt_cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(venue, sym, t0, 1, &[("100", "10")], &[("101", "10")], false),
            t0,
        )
        .unwrap();

        let id_a = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Buy,
                    ("100", "1"),
                    TimeInForce::PostOnly,
                    false,
                    "fifo_a",
                ),
                t0 + 1_000,
            )
            .unwrap();
        let id_b = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Buy,
                    ("100", "1"),
                    TimeInForce::PostOnly,
                    false,
                    "fifo_b",
                ),
                t0 + 2_000,
            )
            .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 10_000).unwrap();
        let _ = sim.drain_due_events(t0 + 10_000);

        // Same-side Buy aggressor 11@100 must NOT consume Buy@100 queue!
        sim.on_market_event_virtual(
            &make_trade(venue, sym, t0 + 15_000, "100", "11", Side::Buy, "same_buy"),
            t0 + 15_000,
        )
        .unwrap();
        assert!(sim.drain_due_events(t0 + 15_000).is_empty());
        assert_eq!(
            sim.simulated_position_virtual(&Symbol::new(sym)),
            Decimal::ZERO
        );

        // Opposite-side Sell aggressor 11@100: consumes public 10 + fills Order A qty=1;
        // Order B sees eff_qty = 11 - 1 = 10 -> reaches ahead=0 with ZERO fill!
        sim.on_market_event_virtual(
            &make_trade(venue, sym, t0 + 20_000, "100", "11", Side::Sell, "sell_11"),
            t0 + 20_000,
        )
        .unwrap();
        let evs1 = sim.drain_due_events(t0 + 20_000);
        let fills1: Vec<_> = evs1
            .iter()
            .filter_map(|e| match e {
                ExecutionEvent::Fill {
                    order_id, quantity, ..
                } => Some((order_id.clone(), quantity.0)),
                _ => None,
            })
            .collect();
        assert_eq!(fills1, vec![(id_a.clone(), dec("1"))]);
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("1"));

        // Subsequent Sell 1@100 proves Order B is now at ahead == 0 and fills cleanly!
        sim.on_market_event_virtual(
            &make_trade(venue, sym, t0 + 25_000, "100", "1", Side::Sell, "sell_1"),
            t0 + 25_000,
        )
        .unwrap();
        let evs2 = sim.drain_due_events(t0 + 25_000);
        let fills2: Vec<_> = evs2
            .iter()
            .filter_map(|e| match e {
                ExecutionEvent::Fill {
                    order_id, quantity, ..
                } => Some((order_id.clone(), quantity.0)),
                _ => None,
            })
            .collect();
        assert_eq!(fills2, vec![(id_b, dec("1"))]);
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("2"));
    }

    // Part B: Exact-lock passive book-cross (best_ask=100 qty=11) also shares FIFO budget
    // across two Buy@100 qty=1 orders behind public qty=10!
    {
        let tt_cfg = TradeThroughPaperConfig {
            fill_delay_ms: 5,
            cancel_delay_ms: 5,
            modify_delay_ms: Some(5),
            response_latency_ms: 0,
            fill_delta_vs_md_ms: 0,
            clock_mode: ClockMode::VirtualEventTime,
            replay_clock: ReplayClockSource::Receive,
            fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
            ..Default::default()
        };
        let mut sim =
            SimulatedExecutionClient::try_with_trade_through_virtual(venue, tt_cfg).unwrap();
        sim.on_market_event_virtual(
            &make_snapshot_levels(venue, sym, t0, 1, &[("100", "10")], &[("101", "10")], false),
            t0,
        )
        .unwrap();

        let id_a = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Buy,
                    ("100", "1"),
                    TimeInForce::PostOnly,
                    false,
                    "lock_a",
                ),
                t0 + 1_000,
            )
            .unwrap();
        let id_b = sim
            .place_order_virtual(
                &make_envelope(
                    venue,
                    sym,
                    Side::Buy,
                    ("100", "1"),
                    TimeInForce::PostOnly,
                    false,
                    "lock_b",
                ),
                t0 + 2_000,
            )
            .unwrap();
        sim.advance_virtual_deadlines_up_to(t0 + 10_000).unwrap();
        let _ = sim.drain_due_events(t0 + 10_000);

        // Book locks at ask=100 qty=11 (bid moved to 99 so book is non-crossed).
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0 + 20_000,
                2,
                &[("99", "10")],
                &[("100", "11")],
                false,
            ),
            t0 + 20_000,
        )
        .unwrap();
        let evs1 = sim.drain_due_events(t0 + 20_000);
        let fills1: Vec<_> = evs1
            .iter()
            .filter_map(|e| match e {
                ExecutionEvent::Fill {
                    order_id, quantity, ..
                } => Some((order_id.clone(), quantity.0)),
                _ => None,
            })
            .collect();
        assert_eq!(fills1, vec![(id_a, dec("1"))]);
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("1"));

        // Lock ask=100 grows 11 -> 12 (+1 delta): fills Order B at ahead=0!
        sim.on_market_event_virtual(
            &make_snapshot_levels(
                venue,
                sym,
                t0 + 30_000,
                3,
                &[("99", "10")],
                &[("100", "12")],
                false,
            ),
            t0 + 30_000,
        )
        .unwrap();
        let evs2 = sim.drain_due_events(t0 + 30_000);
        let fills2: Vec<_> = evs2
            .iter()
            .filter_map(|e| match e {
                ExecutionEvent::Fill {
                    order_id, quantity, ..
                } => Some((order_id.clone(), quantity.0)),
                _ => None,
            })
            .collect();
        assert_eq!(fills2, vec![(id_b, dec("1"))]);
        assert_eq!(sim.simulated_position_virtual(&Symbol::new(sym)), dec("2"));
    }
}

#[tokio::test]
async fn l2_queue_wall_clock_shared_fifo_budget_and_modify_latency_regression() {
    let venue = VenueId::BYBIT_LINEAR;
    let sym = Symbol::new("SOLUSDT");
    let cfg = TradeThroughPaperConfig {
        fill_delay_ms: 50,
        cancel_delay_ms: 50,
        fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
        ..Default::default()
    };
    let mut client = SimulatedExecutionClient::with_trade_through_paper(venue, cfg);

    let make_view = |bids: &[(&str, &str)], asks: &[(&str, &str)], seq: u64, ts: u64| {
        let mut book = TopNSnapshot::new(sym.clone(), 20);
        book.sequence = seq;
        book.generation = 1;
        book.local_receive = Some(LocalReceiveTimestamp::new(ts));
        for (p, q) in bids {
            book.bid_prices.push(Price(dec(p)));
            book.bid_quantities.push(Quantity(dec(q)));
        }
        for (p, q) in asks {
            book.ask_prices.push(Price(dec(p)));
            book.ask_quantities.push(Quantity(dec(q)));
        }
        MarketView {
            orderbooks: [(VenueSymbol::new(venue, sym.clone()), Arc::new(book))]
                .into_iter()
                .collect(),
            arbitrage_opportunities: vec![],
            timestamp: ts,
            version: seq,
        }
    };

    let now = hft_core::now_micros();
    let view0 = make_view(&[("100", "10"), ("99", "5")], &[("101", "10")], 1, now);
    let pub_view = Arc::new(snapshot::ArcSwapPublisher::new(view0.clone()));
    assert!(client.bind_market_reader(pub_view));
    client.connect().await.unwrap();
    let mut stream = client.execution_stream().await.unwrap();

    // 1. P2-1: Modifying an unactivated order must NOT double-count l2_in_view_anchors_count.
    let oid_unact = client
        .place_order(make_limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            Price(dec("100")),
            dec("1"),
            TimeInForce::PostOnly,
            "wall-mod",
        ))
        .await
        .unwrap();
    client.disconnect().await.unwrap();
    let mut drain = || {
        use futures::FutureExt;
        use futures::StreamExt;
        let mut out = Vec::new();
        while let Some(Some(Ok(ev))) = stream.next().now_or_never() {
            out.push(ev);
        }
        out
    };
    let _ = drain();
    client
        .modify_order(&oid_unact, None, Some(Price(dec("99"))))
        .await
        .unwrap();
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_in_view_anchors_count,
        0,
        "unactivated modify_order must not anchor L2 queue early"
    );

    // Activate oid_unact at +60ms -> anchors exactly once at 99 (ahead=5).
    let t0 = Instant::now();
    client
        .tick_at(&view0, t0 + Duration::from_millis(60), now + 60_000)
        .await
        .unwrap();
    let _ = drain();
    assert_eq!(
        client
            .l2_queue_telemetry_snapshot()
            .l2_in_view_anchors_count,
        1
    );

    // 2. P2-1: Modifying an activated order sets eligible_at = now_inst + 50ms.
    // A crossing trade arriving +5ms later MUST be ignored until modify latency elapses!
    let mod_inst = Instant::now();
    client
        .modify_order(&oid_unact, None, Some(Price(dec("100"))))
        .await
        .unwrap();
    let _ = drain();
    let early_trade = Trade {
        symbol: sym.clone(),
        timestamp: now + 70_000,
        price: Price(dec("98")),
        quantity: Quantity(dec("10")),
        side: Side::Sell,
        trade_id: "early_mod_cross".into(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(now + 70_000),
        aggregate: None,
    };
    client
        .process_trade_at(
            &early_trade,
            &view0,
            mod_inst + Duration::from_millis(5),
            now + 70_000,
        )
        .await
        .unwrap();
    assert!(
        drain().is_empty(),
        "WallClock trade before modify_order latency elapsed must NOT fill"
    );

    // After modify delay (+60ms > 50ms), crossing trade fills oid_unact!
    client
        .process_trade_at(
            &early_trade,
            &view0,
            mod_inst + Duration::from_millis(60),
            now + 130_000,
        )
        .await
        .unwrap();
    assert!(drain().iter().any(|e| matches!(
        e,
        ExecutionEvent::Fill { order_id, quantity, .. } if *order_id == oid_unact && quantity.0 == dec("1")
    )));

    // 3. Thread PRRT_kwDOPI0ymc7DcEV8: Two Buy@100 qty=1 behind public qty=10 in WallClock
    // receiving Sell 11@100 fill total qty=1 (Order A fills 1, Order B fills 0 with ahead=0).
    let mut client2 = SimulatedExecutionClient::with_trade_through_paper(
        venue,
        TradeThroughPaperConfig {
            fill_delay_ms: 50,
            cancel_delay_ms: 50,
            fill_model: TradeThroughFillModel::L2Queue(L2QueueConfig::default()),
            ..Default::default()
        },
    );
    let pub_view2 = Arc::new(snapshot::ArcSwapPublisher::new(view0.clone()));
    assert!(client2.bind_market_reader(pub_view2));
    client2.connect().await.unwrap();
    let mut stream2 = client2.execution_stream().await.unwrap();
    let oid_a = client2
        .place_order(make_limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            Price(dec("100")),
            dec("1"),
            TimeInForce::PostOnly,
            "wall-fifo-a",
        ))
        .await
        .unwrap();
    let oid_b = client2
        .place_order(make_limit_intent(
            venue,
            "SOLUSDT",
            Side::Buy,
            Price(dec("100")),
            dec("1"),
            TimeInForce::PostOnly,
            "wall-fifo-b",
        ))
        .await
        .unwrap();
    client2.disconnect().await.unwrap();
    let mut drain2 = || {
        use futures::FutureExt;
        use futures::StreamExt;
        let mut out = Vec::new();
        while let Some(Some(Ok(ev))) = stream2.next().now_or_never() {
            out.push(ev);
        }
        out
    };
    let _ = drain2();
    let t_act = Instant::now() + Duration::from_millis(60);
    client2.tick_at(&view0, t_act, now + 200_000).await.unwrap();
    let _ = drain2();

    let sell_11 = Trade {
        symbol: sym.clone(),
        timestamp: now + 210_000,
        price: Price(dec("100")),
        quantity: Quantity(dec("11")),
        side: Side::Sell,
        trade_id: "wall_sell_11".into(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(now + 210_000),
        aggregate: None,
    };
    client2
        .process_trade_at(
            &sell_11,
            &view0,
            t_act + Duration::from_millis(10),
            now + 210_000,
        )
        .await
        .unwrap();
    let fills_1: Vec<_> = drain2()
        .into_iter()
        .filter_map(|e| match e {
            ExecutionEvent::Fill {
                order_id, quantity, ..
            } => Some((order_id, quantity.0)),
            _ => None,
        })
        .collect();
    assert_eq!(fills_1, vec![(oid_a, dec("1"))]);

    let sell_1 = Trade {
        symbol: sym,
        timestamp: now + 220_000,
        price: Price(dec("100")),
        quantity: Quantity(dec("1")),
        side: Side::Sell,
        trade_id: "wall_sell_1".into(),
        source_venue: Some(venue),
        timestamps: synthetic_ts(now + 220_000),
        aggregate: None,
    };
    client2
        .process_trade_at(
            &sell_1,
            &view0,
            t_act + Duration::from_millis(20),
            now + 220_000,
        )
        .await
        .unwrap();
    let fills_2: Vec<_> = drain2()
        .into_iter()
        .filter_map(|e| match e {
            ExecutionEvent::Fill {
                order_id, quantity, ..
            } => Some((order_id, quantity.0)),
            _ => None,
        })
        .collect();
    assert_eq!(fills_2, vec![(oid_b, dec("1"))]);
}

#[test]
fn p2_2_same_sequence_quote_overlay_matches_between_orderbooks_and_probe_l2_depth() {
    let venue = VenueId::BINANCE_FUTURES;
    let sym = Symbol::new("SOLUSDT");
    let key = VenueSymbol::new(venue, sym.clone());
    let mut agg = AggregationEngine::new();
    agg.register_instrument_precision(key.clone(), precision_for("0.01", "0.1"));

    let t0: Timestamp = 1_796_429_100_000_000;
    let mut out = Vec::new();
    agg.process_market_event_into(
        make_snapshot_levels(
            venue,
            "SOLUSDT",
            t0,
            42,
            &[("100.00", "10.0"), ("99.90", "25.0")],
            &[("100.10", "8.0"), ("100.20", "12.0")],
            false,
        ),
        &mut out,
    );

    // Same-sequence Quote overlay (sequence == 42) refines BBO to 99.95 x 100.05.
    agg.process_market_event_into(
        MarketEvent::Quote(TopOfBook {
            symbol: sym.clone(),
            timestamp: t0 + 100,
            bid: BookLevel {
                price: Price(dec("99.95")),
                quantity: Quantity(dec("5.0")),
            },
            ask: BookLevel {
                price: Price(dec("100.05")),
                quantity: Quantity(dec("4.0")),
            },
            sequence: 42,
            source_venue: Some(venue),
            timestamps: synthetic_ts(t0 + 100),
        }),
        &mut out,
    );

    let snap = agg.get_market_view(&sym).expect("orderbook present");
    let probe = agg
        .probe_l2_depth(&key, Side::Buy, Price(dec("99.95")))
        .expect("probe present");
    assert_eq!(
        probe.best_bid,
        Some((snap.bid_prices[0], snap.bid_quantities[0]))
    );
    assert_eq!(
        probe.best_ask,
        Some((snap.ask_prices[0], snap.ask_quantities[0]))
    );
    assert_eq!(
        probe.best_bid,
        Some((Price(dec("99.95")), Quantity(dec("5.0"))))
    );
    assert_eq!(probe.same_side_level_qty, Quantity(dec("5.0")));
}
