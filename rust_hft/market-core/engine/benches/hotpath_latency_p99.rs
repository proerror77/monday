//! Steady-state quote-to-intent latency gate.
//!
//! Measures one local market event through aggregation, strategy, lifecycle validation, and the
//! execution SPSC queue. Network and exchange push cadence are intentionally excluded.
//!
//! Run with: cargo test -p hft-engine --bench hotpath_latency_p99 --release -- --nocapture

use engine::dataflow::IngestionConfig;
use engine::{create_execution_queues, Engine, EngineConfig, ExecutionQueueConfig};
use hft_core::{OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId};
use ports::{
    AccountView, BookLevel, ExecutionEvent, ExecutionPriceProtection, MarketEvent, MarketSnapshot,
    OrderIntent, Strategy,
};
use std::collections::HashMap;
use std::time::Instant;

struct BenchmarkStrategy;

impl Strategy for BenchmarkStrategy {
    fn on_market_event(&mut self, event: &MarketEvent, _account: &AccountView) -> Vec<OrderIntent> {
        let MarketEvent::Snapshot(snapshot) = event else {
            return Vec::new();
        };
        vec![OrderIntent {
            symbol: snapshot.symbol.clone(),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity::from_f64(0.001).unwrap(),
            order_type: OrderType::Limit,
            price: Some(Price::from_f64(50_001.0).unwrap()),
            time_in_force: TimeInForce::IOC,
            strategy_id: "latency_bench".to_string(),
            target_venue: Some(VenueId::BINANCE),
        }]
    }

    fn on_execution_event(
        &mut self,
        _event: &ExecutionEvent,
        _account: &AccountView,
    ) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        "latency_bench"
    }
}

fn percentile(sorted: &[u64], percentile: f64) -> u64 {
    let index = ((sorted.len() - 1) as f64 * percentile).ceil() as usize;
    sorted[index]
}

fn benchmark_config() -> EngineConfig {
    EngineConfig {
        ingestion: IngestionConfig {
            // This gate measures local latency quantiles, not market freshness.
            // A shared runner may pause one sample beyond the production 2ms
            // freshness cutoff; keep that sample in the measured distribution.
            stale_threshold_us: 1_000_000,
            ..IngestionConfig::high_performance()
        },
        intent_max_latency_us: 1_000_000,
        max_events_per_cycle: 1,
        aggregation_symbols: vec![],
        ..Default::default()
    }
}

fn snapshot(sequence: u64, timestamp: u64) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new("BTCUSDT"),
        timestamp,
        bids: vec![BookLevel {
            price: Price::from_f64(50_000.0).unwrap(),
            quantity: Quantity::from_f64(1.0).unwrap(),
        }],
        asks: vec![BookLevel {
            price: Price::from_f64(50_001.0).unwrap(),
            quantity: Quantity::from_f64(1.0).unwrap(),
        }],
        sequence,
        source_venue: Some(VenueId::BINANCE),
        timestamps: Default::default(),

        provider_identity: None,
        is_synthetic: false,
    })
}

fn apply_latency_bench_execution_gates(engine: &mut Engine) {
    engine
        .set_intent_execution_limits(
            Some(100),
            Some(rust_decimal::Decimal::from(1_000_000)),
            Some(rust_decimal::Decimal::from(10)),
        )
        .expect("bench declares execution ceilings");
    // The latency sample is local queue admission, not canonical-book slippage proof.
    engine.set_execution_price_protection(HashMap::from([(
        VenueId::BINANCE,
        ExecutionPriceProtection::VenueQuote,
    )]));
}

#[test]
fn quote_to_worker_queue_p99_stays_below_budget() {
    const WARMUP: u64 = 1_000;
    const SAMPLES: u64 = 20_000;
    const P99_BUDGET_NS: u64 = 500_000;
    const P999_BUDGET_NS: u64 = 1_000_000;

    let mut engine = Engine::new(benchmark_config());
    engine.register_strategy(BenchmarkStrategy);
    apply_latency_bench_execution_gates(&mut engine);
    let ingester = engine.create_event_ingester_pair();
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);

    let mut run_once = |sequence, engine: &mut Engine| {
        ingester
            .lock()
            .unwrap()
            .ingest(snapshot(sequence, hft_core::now_micros()))
            .unwrap();
        let tick = engine.tick().unwrap();
        let envelopes = worker_queues.receive_envelopes();
        assert_eq!(
            envelopes.len(),
            1,
            "sequence={sequence}, processed={}",
            tick.events_processed
        );
    };

    for sequence in 1..=WARMUP {
        run_once(sequence, &mut engine);
    }

    let mut samples = Vec::with_capacity(SAMPLES as usize);
    for sequence in WARMUP + 1..=WARMUP + SAMPLES {
        let started = Instant::now();
        run_once(sequence, &mut engine);
        samples.push(started.elapsed().as_nanos() as u64);
    }
    samples.sort_unstable();
    let p50 = percentile(&samples, 0.50);
    let p99 = percentile(&samples, 0.99);
    let p999 = percentile(&samples, 0.999);
    println!(
        "quote_to_worker_queue samples={SAMPLES} warmup={WARMUP} p50_ns={p50} p99_ns={p99} p999_ns={p999} p99_budget_ns={P99_BUDGET_NS} p999_budget_ns={P999_BUDGET_NS}"
    );
    assert!(
        p99 <= P99_BUDGET_NS,
        "quote-to-worker p99 {p99}ns exceeds {P99_BUDGET_NS}ns"
    );
    assert!(
        p999 <= P999_BUDGET_NS,
        "quote-to-worker p999 {p999}ns exceeds {P999_BUDGET_NS}ns"
    );
}

#[test]
fn latency_fixture_preserves_a_paused_sample_without_changing_production_freshness() {
    let production = EngineConfig {
        ingestion: IngestionConfig::high_performance(),
        ..benchmark_config()
    };
    for (config, expected) in [(production, 0), (benchmark_config(), 1)] {
        let mut engine = Engine::new(config);
        engine.register_strategy(BenchmarkStrategy);
        apply_latency_bench_execution_gates(&mut engine);
        let ingester = engine.create_event_ingester_pair();
        let (engine_queues, mut worker_queues) =
            create_execution_queues(ExecutionQueueConfig::default());
        engine.set_execution_queues(engine_queues);
        // Simulate a 5ms descheduling gap before ingestion. Production must
        // discard this event; the quantile fixture must measure its output.
        ingester
            .lock()
            .unwrap()
            .ingest(snapshot(1, hft_core::now_micros().saturating_sub(5_000)))
            .unwrap();
        let result = engine.tick().unwrap();
        assert_eq!(result.events_processed, expected);
        assert_eq!(worker_queues.receive_envelopes().len(), expected as usize);
    }
}

/// Measures both dispatch adapters with identical strategy fan-out. Every proposal
/// has a stable client ID and an expired deadline. This exercises feedback and
/// keeps the number of ledger reservations constant throughout the measurement.
struct ExpiredProposal {
    id: String,
    outcomes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Strategy for ExpiredProposal {
    fn name(&self) -> &str {
        &self.id
    }

    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        let mut proposals = BenchmarkStrategy.on_market_event(event, account);
        for proposal in &mut proposals {
            proposal.strategy_id.clone_from(&self.id);
        }
        proposals
    }

    fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn intent_semantic_deadline(&self, _: &OrderIntent) -> Option<u64> {
        Some(1)
    }

    fn intent_client_order_id(&self, _: &OrderIntent) -> Option<String> {
        Some(self.id.clone())
    }

    fn wants_delivery_feedback(&self) -> bool {
        true
    }

    fn observe_intent_submission(
        &mut self,
        _: &OrderIntent,
        result: ports::IntentSubmissionResult<'_>,
    ) {
        assert!(matches!(
            result,
            ports::IntentSubmissionResult::NotSubmitted
        ));
        self.outcomes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[test]
fn live_and_replay_expired_proposals() {
    const STRATEGIES: usize = 16;
    const WARMUP: u64 = 1_000;
    const SAMPLES: u64 = 20_000;
    for replay in [false, true] {
        let mut engine = Engine::new(benchmark_config());
        let outcomes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut venues = HashMap::new();
        for index in 0..STRATEGIES {
            let id = format!("strategy_{index}");
            venues.insert(id.clone(), VenueId::BINANCE);
            engine.register_strategy(ExpiredProposal {
                id,
                outcomes: outcomes.clone(),
            });
        }
        engine.set_strategy_venue_mapping(venues);
        apply_latency_bench_execution_gates(&mut engine);
        let ingester = engine.create_event_ingester_pair();
        let mut samples = Vec::with_capacity(SAMPLES as usize);
        for sequence in 1..=WARMUP + SAMPLES {
            let started = Instant::now();
            if replay {
                let now = 1_000_000 + sequence;
                let output = engine
                    .step_wire_packet_deterministic(now, vec![snapshot(sequence, now)], |_| {
                        Vec::new()
                    })
                    .unwrap();
                assert!(output.submitted_intents.is_empty());
            } else {
                ingester
                    .lock()
                    .unwrap()
                    .ingest(snapshot(sequence, hft_core::now_micros()))
                    .unwrap();
                assert_eq!(engine.tick().unwrap().orders_generated, 0);
            }
            if sequence > WARMUP {
                samples.push(started.elapsed().as_nanos() as u64);
            }
        }
        let callbacks = outcomes.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(callbacks, STRATEGIES * (SAMPLES + WARMUP) as usize);
        samples.sort_unstable();
        println!(
            "expired replay={replay} callbacks={callbacks} samples={SAMPLES} p50_ns={} p99_ns={}",
            percentile(&samples, 0.50),
            percentile(&samples, 0.99)
        );
    }
}

/// Count a callback without producing orders or adding reservations to the ledger.
struct VenueObserver {
    id: String,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Strategy for VenueObserver {
    fn name(&self) -> &str {
        &self.id
    }

    fn on_market_event(&mut self, _: &MarketEvent, _: &AccountView) -> Vec<OrderIntent> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Vec::new()
    }

    fn on_execution_event(&mut self, _: &ExecutionEvent, _: &AccountView) -> Vec<OrderIntent> {
        Vec::new()
    }
}

#[test]
#[ignore = "release benchmark for live and replay subscription fanout"]
fn strategy_venue_fanout() {
    const WARMUP: u64 = 1_000;
    const SAMPLES: u64 = 20_000;
    for replay in [false, true] {
        for (total, local) in [(1, 1), (10, 1), (100, 10), (10, 10), (100, 100)] {
            let mut engine = Engine::new(benchmark_config());
            let mut venues = HashMap::new();
            let mut counters = Vec::new();
            for idx in 0..total {
                let id = format!("observer_{idx}");
                let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                counters.push(calls.clone());
                let venue = if idx % (total / local) == 0 {
                    VenueId::BINANCE
                } else {
                    VenueId::BITGET
                };
                venues.insert(id.clone(), venue);
                engine.register_strategy(VenueObserver { id, calls });
            }
            engine.set_strategy_venue_mapping(venues);
            let ingester = engine.create_event_ingester_pair();
            let mut samples = Vec::with_capacity(SAMPLES as usize);
            for sequence in 1..=WARMUP + SAMPLES {
                let started = Instant::now();
                if replay {
                    let now = 1_000_000 + sequence;
                    let output = engine
                        .step_wire_packet_deterministic(now, vec![snapshot(sequence, now)], |_| {
                            Vec::new()
                        })
                        .unwrap();
                    assert!(output.submitted_intents.is_empty());
                } else {
                    ingester
                        .lock()
                        .unwrap()
                        .ingest(snapshot(sequence, hft_core::now_micros()))
                        .unwrap();
                    assert_eq!(engine.tick().unwrap().orders_generated, 0);
                }
                if sequence > WARMUP {
                    samples.push(started.elapsed().as_nanos() as u64);
                }
            }
            for (idx, calls) in counters.iter().enumerate() {
                let expected = if idx % (total / local) == 0 {
                    SAMPLES + WARMUP
                } else {
                    0
                };
                assert_eq!(
                    calls.load(std::sync::atomic::Ordering::Relaxed),
                    expected as usize
                );
            }
            samples.sort_unstable();
            println!(
                "fanout replay={replay} total={total} local={local} p50_ns={} p99_ns={}",
                percentile(&samples, 0.50),
                percentile(&samples, 0.99)
            );
        }
    }
}
