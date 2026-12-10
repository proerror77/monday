//! Deterministic discrete-event replay driver orchestrating `Engine`,
//! `DefaultRiskManager<VirtualRiskClock>`, `AccountLedger`, and
//! `SimulatedExecutionClient(ClockMode::VirtualEventTime)`.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use engine::{AccountLedger, Engine};
use hft_core::{HftError, HftResult, OrderId, Symbol, Timestamp, VenueSymbol};
use ports::{MarketEvent, OrderIntentEnvelope, Strategy};
use risk::{DefaultRiskManager, ProjectedExposureRiskManager, RiskClock};

use crate::replay::summary::{BboTraceHasher, ExecutionTraceHasher, ReplaySummary};
use crate::replay::tape_reader::{
    load_wire_tape, load_wire_tape_from_bytes, LoadedWireTape, ReplayTapeFrame, TapeLoadStats,
};
use crate::replay::ReplayConfig;
use crate::system_builder::{ClockMode, SimulatedExecutionClient};

/// Deterministic shared virtual clock implementing [`risk::RiskClock`] so
/// `DefaultRiskManager` never reads system wall time during replay.
#[derive(Debug, Clone)]
pub struct VirtualRiskClock {
    now_us: Arc<AtomicU64>,
}

impl VirtualRiskClock {
    pub fn new(initial_ts_us: Timestamp) -> Self {
        Self {
            now_us: Arc::new(AtomicU64::new(initial_ts_us)),
        }
    }

    #[inline]
    pub fn set(&self, ts_us: Timestamp) {
        self.now_us.store(ts_us, Ordering::Relaxed);
    }
}

impl RiskClock for VirtualRiskClock {
    #[inline]
    fn now_us(&self) -> Timestamp {
        self.now_us.load(Ordering::Relaxed)
    }
}

/// Deterministic real-tape replay runner.
pub struct ReplayDriver;

impl ReplayDriver {
    /// Load a `.ndjson` or `.ndjson.gz` tape file and execute a deterministic replay.
    pub fn run_tape_file(
        config: ReplayConfig,
        path: impl AsRef<Path>,
        strategy: Box<dyn Strategy>,
    ) -> HftResult<ReplaySummary> {
        validate_replay_config(&config)?;
        let loaded = load_wire_tape(
            path,
            config.venue,
            config.clock_source,
            config.max_allowed_ts_us,
        )?;
        Self::run_loaded_tape(config, &loaded, strategy)
    }

    /// Decode a `.ndjson` or `.ndjson.gz` tape from raw bytes and execute a deterministic replay.
    pub fn run_tape_bytes(
        config: ReplayConfig,
        raw_bytes: &[u8],
        strategy: Box<dyn Strategy>,
    ) -> HftResult<ReplaySummary> {
        validate_replay_config(&config)?;
        let loaded = load_wire_tape_from_bytes(
            raw_bytes,
            config.venue,
            config.clock_source,
            config.max_allowed_ts_us,
        )?;
        Self::run_loaded_tape(config, &loaded, strategy)
    }

    /// Execute a deterministic replay over an already-loaded [`LoadedWireTape`].
    pub fn run_loaded_tape(
        config: ReplayConfig,
        tape: &LoadedWireTape,
        strategy: Box<dyn Strategy>,
    ) -> HftResult<ReplaySummary> {
        Self::run_frames(
            config,
            tape.fixture_sha256.clone(),
            &tape.frames,
            tape.stats,
            strategy,
        )
    }

    /// Execute a deterministic replay over caller-supplied wire frames.
    pub fn run_frames(
        config: ReplayConfig,
        fixture_sha256: String,
        frames: &[ReplayTapeFrame],
        load_stats: TapeLoadStats,
        strategy: Box<dyn Strategy>,
    ) -> HftResult<ReplaySummary> {
        validate_replay_config(&config)?;

        let initial_ts_us = frames.first().map_or(0, |f| f.replay_ts_us);
        let lookahead_us = if config.simulator_config.fill_delta_vs_md_ms < 0 {
            config
                .simulator_config
                .fill_delta_vs_md_ms
                .unsigned_abs()
                .saturating_mul(1_000)
        } else {
            0
        };

        let mut simulator = SimulatedExecutionClient::try_new_virtual(
            config.venue,
            config.simulator_config.clone(),
        )?;
        let mut engine = Engine::new_deterministic(config.engine_config.clone(), initial_ts_us);
        let virtual_clock = VirtualRiskClock::new(initial_ts_us);

        configure_engine_and_simulator(
            &config,
            frames,
            strategy,
            &virtual_clock,
            &mut engine,
            &mut simulator,
        );

        let mut bbo_hasher = BboTraceHasher::new();
        let mut exec_hasher = ExecutionTraceHasher::new();
        let mut crossed_frames = load_stats.crossed_frames;
        let mut gapped_frames = load_stats.gapped_frames;
        let mut stale_frames: u64 = 0;
        let mut packet_end_count: u64 = 0;

        let mut sim_idx: usize = 0;
        let mut pub_idx: usize = 0;

        loop {
            let t_sim_md = frames
                .get(sim_idx)
                .map(|frame| frame.replay_ts_us.saturating_sub(lookahead_us));
            let t_pub_md = frames.get(pub_idx).map(|frame| frame.replay_ts_us);
            let t_sim_internal = simulator.next_internal_deadline_ts();
            let t_due_exec = simulator.next_due_event_ts();

            let Some(t_next) = [t_sim_md, t_pub_md, t_sim_internal, t_due_exec]
                .into_iter()
                .flatten()
                .min()
            else {
                break;
            };

            simulator.advance_virtual_deadlines_up_to(t_next)?;

            while let Some(frame) = frames.get(sim_idx) {
                let trigger_ts = frame.replay_ts_us.saturating_sub(lookahead_us);
                if trigger_ts > t_next {
                    break;
                }
                for event in &frame.events {
                    simulator.on_market_event_virtual(event, trigger_ts)?;
                }
                sim_idx += 1;
            }

            if t_pub_md == Some(t_next) {
                virtual_clock.set(t_next);
                let frame = &frames[pub_idx];
                let packet_out =
                    engine.step_wire_packet_deterministic(t_next, frame.events.clone(), |ts| {
                        let reports = simulator.drain_due_events(ts);
                        for report in &reports {
                            exec_hasher.record_event(report);
                        }
                        reports
                    })?;

                let any_book_crossed =
                    bbo_hasher.record_orderbooks(t_next, engine.latest_orderbooks());
                if any_book_crossed || packet_out.entered_crossed > 0 {
                    crossed_frames = crossed_frames.saturating_add(1);
                }
                gapped_frames = gapped_frames.saturating_add(packet_out.entered_gapped);
                stale_frames = stale_frames.saturating_add(packet_out.entered_stale);
                if packet_out.packet_end_notified {
                    packet_end_count = packet_end_count.saturating_add(1);
                }

                forward_cancels(&mut simulator, &packet_out.cancel_requests, t_next)?;
                forward_intents(
                    &mut engine,
                    &mut simulator,
                    &packet_out.submitted_intents,
                    t_next,
                    &mut exec_hasher,
                )?;
                pub_idx += 1;
            } else if simulator
                .next_due_event_ts()
                .is_some_and(|due_ts| due_ts <= t_next)
            {
                virtual_clock.set(t_next);
                let reports = simulator.drain_due_events(t_next);
                for report in &reports {
                    exec_hasher.record_event(report);
                }
                let cancels = engine.apply_execution_reports_deterministic(&reports, t_next)?;
                forward_cancels(&mut simulator, &cancels, t_next)?;
            }
        }

        let ledger_checkpoint_digest = engine
            .account_ledger()
            .export_checkpoint()
            .canonical_state_digest
            .unwrap_or_default();

        let (frame_count, event_count, min_event_ts_us, max_event_ts_us) =
            if load_stats.frame_count > 0 {
                (
                    load_stats.frame_count,
                    load_stats.event_count,
                    load_stats.min_event_ts_us,
                    load_stats.max_event_ts_us,
                )
            } else {
                summarize_frames(frames)
            };

        Ok(ReplaySummary {
            fixture_sha256,
            frame_count,
            event_count,
            min_event_ts_us,
            max_event_ts_us,
            crossed_frames,
            gapped_frames,
            stale_frames,
            order_count: exec_hasher.order_count,
            fill_count: exec_hasher.fill_count,
            cancel_count: exec_hasher.cancel_count,
            packet_end_count,
            bbo_trace_sha256: bbo_hasher.finalize_hex(),
            execution_events_sha256: exec_hasher.finalize_hex(),
            ledger_checkpoint_digest,
        })
    }
}

fn validate_replay_config(config: &ReplayConfig) -> HftResult<()> {
    if config.simulator_config.clock_mode != ClockMode::VirtualEventTime {
        return Err(HftError::Config(
            "ReplayDriver requires ClockMode::VirtualEventTime".into(),
        ));
    }
    if config.simulator_config.replay_clock != config.clock_source {
        return Err(HftError::Config(format!(
            "ReplayConfig clock_source ({:?}) must match simulator_config.replay_clock ({:?})",
            config.clock_source, config.simulator_config.replay_clock
        )));
    }
    config.simulator_config.validate()?;
    Ok(())
}

fn configure_engine_and_simulator(
    config: &ReplayConfig,
    frames: &[ReplayTapeFrame],
    strategy: Box<dyn Strategy>,
    virtual_clock: &VirtualRiskClock,
    engine: &mut Engine,
    simulator: &mut SimulatedExecutionClient,
) {
    let strategy_name = strategy.name().to_string();
    engine.set_account_ledger(AccountLedger::with_cash_balance(config.initial_cash_usd));
    engine.set_strategy_account_mapping(HashMap::from([(
        strategy_name.clone(),
        config.default_account.clone(),
    )]));
    engine.set_strategy_venue_mapping(HashMap::from([(strategy_name, config.venue)]));
    engine.set_execution_price_protection(HashMap::from([(config.venue, config.price_protection)]));
    if config.enable_final_cancel_venue {
        engine.set_final_cancellation_venues(HashSet::from([config.venue]));
    }

    let mut precision_keys: Vec<&Symbol> = config.instrument_precisions.keys().collect();
    precision_keys.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    for sym in precision_keys {
        let precision = config.instrument_precisions[sym].clone();
        engine.register_instrument_precision(
            VenueSymbol::new(config.venue, sym.clone()),
            precision.clone(),
        );
        simulator.register_instrument_precision_virtual(sym.clone(), precision);
    }

    let mut symbols = BTreeSet::new();
    for frame in frames {
        for event in &frame.events {
            if let Some(sym) = extract_symbol(event) {
                symbols.insert(sym.as_str().to_string());
            }
        }
    }
    for sym in symbols {
        engine.register_feed_symbol(config.venue, Symbol::new(sym));
    }

    let base_risk = Box::new(DefaultRiskManager::with_clock(
        config.risk_config.clone(),
        virtual_clock.clone(),
    ));
    let projected_risk = ProjectedExposureRiskManager::new(
        base_risk,
        config.risk_config.max_position_per_symbol.0,
        config.risk_config.max_global_notional,
    )
    .with_max_concurrent_positions(config.risk_config.max_concurrent_positions)
    .with_max_pending_order_notional(config.risk_config.max_pending_order_notional);
    engine.register_risk_manager(projected_risk);
    engine.register_strategy_boxed(strategy);
}

fn forward_cancels(
    simulator: &mut SimulatedExecutionClient,
    cancel_ids: &[OrderId],
    now_us: Timestamp,
) -> HftResult<()> {
    for order_id in cancel_ids {
        simulator.cancel_order_virtual(order_id, now_us)?;
    }
    Ok(())
}

fn forward_intents(
    engine: &mut Engine,
    simulator: &mut SimulatedExecutionClient,
    intents: &[OrderIntentEnvelope],
    now_us: Timestamp,
    exec_hasher: &mut ExecutionTraceHasher,
) -> HftResult<()> {
    for envelope in intents {
        if let Err(err) = simulator.place_order_virtual(envelope, now_us) {
            let reason = err.to_string();
            exec_hasher.record_event(&ports::ExecutionEvent::OrderReject {
                order_id: OrderId(envelope.client_order_id.clone()),
                reason: reason.clone(),
                timestamp: now_us,
            });
            let cancels = engine.apply_unsubmitted_intent_rejection_deterministic(
                &envelope.client_order_id,
                &reason,
                now_us,
            )?;
            forward_cancels(simulator, &cancels, now_us)?;
        }
    }
    Ok(())
}

fn summarize_frames(frames: &[ReplayTapeFrame]) -> (u64, u64, Timestamp, Timestamp) {
    let frame_count = frames.len() as u64;
    let mut event_count: u64 = 0;
    let mut min_ts = Timestamp::MAX;
    let mut max_ts = 0;
    for frame in frames {
        event_count = event_count.saturating_add(frame.events.len() as u64);
        min_ts = min_ts.min(frame.replay_ts_us);
        max_ts = max_ts.max(frame.replay_ts_us);
    }
    if frame_count == 0 {
        min_ts = 0;
    }
    (frame_count, event_count, min_ts, max_ts)
}

fn extract_symbol(event: &MarketEvent) -> Option<&Symbol> {
    match event {
        MarketEvent::Snapshot(s) => Some(&s.symbol),
        MarketEvent::Update(u) => Some(&u.symbol),
        MarketEvent::Quote(q) => Some(&q.symbol),
        MarketEvent::Trade(t) => Some(&t.symbol),
        MarketEvent::Bar(b) => Some(&b.symbol),
        MarketEvent::Disconnect { symbol, .. } => symbol.as_ref(),
        _ => None,
    }
}
