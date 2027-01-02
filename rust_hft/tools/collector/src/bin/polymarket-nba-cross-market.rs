use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use hft_collector::nba_cross_market::{
    breaking_injury_stream::DEFAULT_BLUESKY_HANDLES,
    foundry_v3::{
        build_monday_v3_batches, push_projection_to_foundry_locked, write_shadow_etl_snapshot,
        FoundryPushReceipt, FoundryTargetConfig, ProjectionBuildInput, ProjectionOptions,
        RelatePlanCache, ShadowEtlReceipt, DEFAULT_MAX_STALE_MS, ONTOLOGY_VERSION,
    },
    inplay_ontology::{build_event_checkpoint_for_game, BuildEventCheckpointInput},
    l2_inplay_tape::{
        arm_ontology_adjudicated_dead_ball_quotes,
        arm_ontology_adjudicated_dead_ball_quotes_cached, classify_inplay_shadow_phase,
        persist_l2_tape_acquisition_failure_cancel,
        persist_l2_tape_acquisition_failure_cancel_cached, persist_l2_tape_frame,
        persist_l2_tape_frame_cached, revoke_unapproved_ontology_dead_ball_quotes,
        revoke_unapproved_ontology_dead_ball_quotes_cached, verify_l2_tape_chain,
        InPlayShadowPhase, NbaL2GameTapeRecord, VerifiedTapeWatermark, DEFAULT_L2_TAPE_DEPTH,
    },
    ledger::{
        load_replayed_shadow_ledger_locked, load_replayed_shadow_ledger_locked_cached,
        persist_acquisition_failure_cancel_locked,
        persist_acquisition_failure_cancel_locked_cached, persist_scan_frame_and_ledger_locked,
        persist_scan_frame_and_ledger_locked_cached, StateDirWriterLock, VerifiedLedgerWatermark,
    },
    market_data::NbaMarketDataClient,
    model::{evaluate_aligned_game, AlignedGameInput, GameScanReport},
    shock_foundry_v3::ShockFoundryConfig,
    spec::{default_nba_slate_date_iso, sha256_hex, ExecutionAction, NbaCrossMarketSpec},
    ws_shock_recorder::{
        run_subsecond_shock_watcher, verify_shock_tape_chain, ShockWatchConfig,
    },
};
use hft_collector::polymarket_live_recorder::install_tls_crypto_provider;
use hft_fs_safety::{write_json_atomic, WritePolicy};
use serde::Serialize;

const BUILD_SOURCE_REVISION: &str = match option_env!("MONDAY_SOURCE_REVISION") {
    Some(value) => value,
    None => "unbound-source-revision",
};

#[derive(Debug, Parser)]
#[command(
    name = "polymarket-nba-cross-market",
    version = BUILD_SOURCE_REVISION,
    about = "Read-only Polymarket x Kalshi x Vig-Free Sportsbook NBA Weak-Signal L2 Shadow Scanner & MondayV3 Pusher"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a single read-only cross-market NBA scan and optionally push to MondayV3.
    Scan(ScanArgs),
    /// Run periodic read-only cross-market NBA scans until SIGINT/SIGTERM or `--max-cycles`.
    Daemon(DaemonArgs),
    /// Verify RFC-8785 JCS SHA-256 hash chain and Shadow state summary of a recorded L2 tape dir.
    VerifyTape(VerifyTapeArgs),
    /// Run the read-only sub-second Dual-Venue WS Shock Detector & Breaking-Injury RAPM Shadow Watcher.
    WatchShocks(WatchShocksArgs),
    /// Verify RFC-8785 JCS SHA-256 hash chain of `<shock-dir>/shock_events.jsonl`.
    VerifyShockTape(VerifyShockTapeArgs),
}

#[derive(Debug, Clone, Args)]
struct VerifyTapeArgs {
    /// Directory containing `l2_tape.jsonl` and `inplay_shadow_state.json`.
    #[arg(long)]
    tape_dir: PathBuf,
}

#[derive(Debug, Clone, Args)]
struct VerifyShockTapeArgs {
    /// Directory containing `shock_events.jsonl`.
    #[arg(long)]
    shock_dir: PathBuf,
}

#[derive(Debug, Clone, Args)]
struct WatchShocksArgs {
    /// Directory for hash-chained `shock_events.jsonl` and atomic `shock_watcher_status.json`.
    #[arg(long)]
    shock_dir: PathBuf,

    /// Path to RFC-8785 JCS SHA-256-sealed `monday.nba_rapm_player_table.v1` JSON artifact.
    #[arg(long)]
    rapm_table: PathBuf,

    /// Optional single NBA slate date (`YYYY-MM-DD`); defaults to today + tomorrow US-Eastern NBA slate (UTC-7h rollover).
    #[arg(long)]
    date: Option<String>,

    /// Seconds between single-GET Kalshi `KXNBAGAME` public ticker polls (minimum 2s).
    #[arg(long, default_value_t = 2)]
    kalshi_poll_secs: u64,

    /// Minimum 30s Kalshi jump in basis points to record a cross-venue shock.
    #[arg(long, default_value_t = 300.0)]
    min_kalshi_shock_bps: f64,

    /// Minimum net Polymarket lag edge in basis points (after V2 taker fee) for Shadow snipe.
    #[arg(long, default_value_t = 100.0)]
    min_lag_net_edge_bps: f64,

    /// Minimum net RAPM edge in probability units (after V2 taker fee) for breaking-injury snipe.
    #[arg(long, default_value_t = 0.015)]
    min_rapm_net_edge_prob: f64,

    /// Minimum fillable USD under ceiling for an actionable Shadow snipe.
    #[arg(long, default_value_t = 25.0)]
    min_fillable_usd: f64,

    /// Pre-tipoff freeze buffer in seconds (never fires after tipoff minus this window).
    #[arg(long, default_value_t = 60)]
    tipoff_freeze_secs: i64,

    /// Comma-separated Bluesky handles or `did:plc:...` IDs watched via official Jetstream WS.
    #[arg(long)]
    bluesky_handles: Option<String>,

    /// Optional file containing X API v2 Filtered Stream bearer token (never passed as CLI arg).
    #[arg(long)]
    x_bearer_token_file: Option<PathBuf>,

    /// Optional bounded runtime in seconds (`0` = run until SIGINT/SIGTERM).
    #[arg(long, default_value_t = 0)]
    max_runtime_secs: u64,

    /// Project actionable shadow signals into eight reusable MondayV3 slots.
    #[arg(long)]
    push_foundry: bool,

    /// Include game checkpoints for shock observations.
    #[arg(long, requires = "push_foundry")]
    push_foundry_event_checkpoints: bool,

    /// MDN Foundry base URL (HTTPS or loopback HTTP).
    #[arg(long, default_value = "http://127.0.0.1:4780")]
    foundry_url: String,

    /// File containing the Foundry operator bearer token (re-read on each push; never CLI arg).
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// Foundry RLS organization ID.
    #[arg(long, default_value = "monday")]
    org: String,

    /// Foundry Ontology ID.
    #[arg(long, default_value = "MondayV3")]
    ontology: String,
}

#[derive(Debug, Clone, Args)]
struct ScanArgs {
    /// Target NBA slate date (`YYYY-MM-DD`); defaults to current US-Eastern NBA slate date (UTC-7h rollover).
    #[arg(long)]
    date: Option<String>,

    /// Directory for append-only `snapshots.jsonl` and atomic `shadow_ledger.json`.
    #[arg(long)]
    state_dir: PathBuf,

    /// Push changed market facts and actionable research candidates to MondayV3.
    #[arg(long)]
    push_foundry: bool,

    #[command(flatten)]
    projection: ProjectionOptions,

    /// Local directory for isolated Shadow Research ETL snapshots (`monday.shadow_etl_snapshot.v1`).
    /// Defaults to `<state_dir>/shadow-etl` when `--push-foundry` is enabled.
    #[arg(long)]
    etl_dir: Option<PathBuf>,

    /// Optional directory for full top-20 Polymarket L2 orderbook tape (`l2_tape.jsonl`) and
    /// live in-play dead-ball Shadow state machine (`inplay_shadow_state.json`).
    #[arg(long)]
    record_l2_tape: Option<PathBuf>,

    /// MDN Foundry base URL (HTTPS or loopback HTTP).
    #[arg(long, default_value = "http://127.0.0.1:4780")]
    foundry_url: String,

    /// File containing the Foundry operator bearer token (never passed on CLI command line).
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// Foundry RLS organization ID.
    #[arg(long, default_value = "monday")]
    org: String,

    /// Foundry Ontology ID.
    #[arg(long, default_value = "MondayV3")]
    ontology: String,

    /// Optional JSON receipt output path.
    #[arg(long)]
    output_json: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
struct DaemonArgs {
    #[command(flatten)]
    scan: ScanArgs,

    /// Seconds between consecutive cross-market scans in calm (pre-game / post-game) mode.
    #[arg(long, default_value_t = 120)]
    interval_secs: u64,

    /// High-frequency L2 capture interval (seconds) during dead-ball intermissions,
    /// tipoff freeze, and the post-dead-ball volatility-expansion tail.
    #[arg(long, default_value_t = 10)]
    deadball_interval_secs: u64,

    /// In-play L2 capture interval (seconds) during active live play outside the
    /// post-dead-ball hold window.
    #[arg(long, default_value_t = 20)]
    live_interval_secs: u64,

    /// Seconds to hold high-frequency dead-ball cadence after a dead-ball ends so
    /// post-intermission volatility expansion and 5m Maker markouts are captured.
    #[arg(long, default_value_t = 300)]
    post_deadball_hold_secs: u64,

    /// Minimum seconds between routine `--push-foundry` calls during high-frequency bursts.
    /// Entering or leaving dead-ball / tipoff freeze always bypasses this throttle.
    #[arg(long, default_value_t = 60)]
    foundry_push_interval_secs: u64,

    /// Optional bounded cycle count (`0` = run until SIGINT/SIGTERM).
    #[arg(long, default_value_t = 0)]
    max_cycles: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdaptiveCadenceConfig {
    calm_interval_secs: u64,
    deadball_interval_secs: u64,
    live_interval_secs: u64,
    post_deadball_hold_secs: u64,
    foundry_push_interval_secs: u64,
}

impl From<&DaemonArgs> for AdaptiveCadenceConfig {
    fn from(args: &DaemonArgs) -> Self {
        let calm = args.interval_secs.max(5);
        Self {
            calm_interval_secs: calm,
            deadball_interval_secs: args.deadball_interval_secs.clamp(5, calm),
            live_interval_secs: args.live_interval_secs.clamp(5, calm),
            post_deadball_hold_secs: args.post_deadball_hold_secs,
            foundry_push_interval_secs: args.foundry_push_interval_secs,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct AdaptiveCadenceState {
    deadball_hold_until_ms: i64,
    last_foundry_attempt_ms: Option<i64>,
    last_foundry_success_ms: Option<i64>,
    next_interval_secs: Option<u64>,
    last_game_phases: BTreeMap<String, InPlayShadowPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdaptiveCadenceDecision {
    regime: &'static str,
    next_interval_secs: u64,
    critical_phase_transition: bool,
}

fn is_critical_deadball_phase(phase: InPlayShadowPhase) -> bool {
    matches!(
        phase,
        InPlayShadowPhase::InPlayDeadBallIntermission | InPlayShadowPhase::TipoffFreezeCancel
    )
}

fn has_critical_phase_transition(
    prev: &BTreeMap<String, InPlayShadowPhase>,
    curr: &BTreeMap<String, InPlayShadowPhase>,
) -> bool {
    for (slug, &curr_phase) in curr {
        let prev_phase = prev.get(slug).copied();
        if prev_phase != Some(curr_phase)
            && (is_critical_deadball_phase(curr_phase)
                || prev_phase.is_some_and(is_critical_deadball_phase))
        {
            return true;
        }
    }
    for (slug, &prev_phase) in prev {
        if !curr.contains_key(slug) && is_critical_deadball_phase(prev_phase) {
            return true;
        }
    }
    false
}

fn should_push_foundry_this_cycle(
    push_enabled: bool,
    now_utc_ms: i64,
    last_foundry_attempt_ms: Option<i64>,
    critical_phase_transition: bool,
    foundry_push_interval_secs: u64,
) -> bool {
    if !push_enabled {
        return false;
    }
    if critical_phase_transition {
        return true;
    }
    match last_foundry_attempt_ms {
        None => true,
        Some(prev_ms) => {
            let min_gap_ms = i64::try_from(foundry_push_interval_secs)
                .unwrap_or(60)
                .saturating_mul(1_000);
            now_utc_ms.saturating_sub(prev_ms) >= min_gap_ms
        }
    }
}

fn compute_adaptive_cadence(
    now_utc_ms: i64,
    game_phases: &BTreeMap<String, InPlayShadowPhase>,
    state: &mut AdaptiveCadenceState,
    cfg: &AdaptiveCadenceConfig,
) -> AdaptiveCadenceDecision {
    let critical_phase_transition =
        has_critical_phase_transition(&state.last_game_phases, game_phases);
    let has_deadball = game_phases
        .values()
        .copied()
        .any(is_critical_deadball_phase);
    let has_live_active = game_phases
        .values()
        .any(|&p| p == InPlayShadowPhase::InPlayLiveActive);

    if has_deadball {
        let hold_ms = i64::try_from(cfg.post_deadball_hold_secs)
            .unwrap_or(300)
            .saturating_mul(1_000);
        state.deadball_hold_until_ms = now_utc_ms.saturating_add(hold_ms);
    }

    let (regime, next_interval_secs) = if has_deadball {
        ("deadball_hf_burst", cfg.deadball_interval_secs)
    } else if has_live_active && now_utc_ms < state.deadball_hold_until_ms {
        ("post_deadball_hold_burst", cfg.deadball_interval_secs)
    } else if has_live_active {
        ("inplay_live_fast", cfg.live_interval_secs)
    } else {
        ("calm", cfg.calm_interval_secs)
    };

    state.next_interval_secs = Some(next_interval_secs);
    state.last_game_phases = game_phases.clone();
    AdaptiveCadenceDecision {
        regime,
        next_interval_secs,
        critical_phase_transition,
    }
}

#[derive(Debug, Serialize)]
struct CliRunSummary {
    producer: &'static str,
    source_revision: &'static str,
    date_iso: String,
    captured_utc_ms: i64,
    frame_sha256: String,
    frame_count: usize,
    game_count: usize,
    actionable_signals: usize,
    open_maker_quotes: usize,
    filled_positions: usize,
    cadence_regime: String,
    next_interval_secs: Option<u64>,
    game_phases: BTreeMap<String, String>,
    foundry_push_throttled: bool,
    last_foundry_attempt_ms: Option<i64>,
    last_foundry_success_ms: Option<i64>,
    l2_tape_frame_sha256: Option<String>,
    shadow_etl_receipt: Option<ShadowEtlReceipt>,
    foundry_push: Option<FoundryPushReceipt>,
}

#[derive(Debug, Clone, Default)]
struct DaemonRuntimeState {
    cadence: AdaptiveCadenceState,
    ledger_watermark: VerifiedLedgerWatermark,
    tape_watermark: VerifiedTapeWatermark,
    relate_cache: RelatePlanCache,
}

fn compute_paced_sleep_secs(target_interval_secs: u64, cycle_elapsed_secs: u64) -> u64 {
    target_interval_secs.saturating_sub(cycle_elapsed_secs).max(1)
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI acquisition boundary injects UTC wall-clock timestamp and US-Eastern NBA slate date into pure scanner"
)]
fn boundary_utc_now() -> (i64, String) {
    let now = Utc::now();
    (now.timestamp_millis(), default_nba_slate_date_iso(now))
}

fn validate_date_iso(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() != 3
        || parts[0].len() != 4
        || parts[1].len() != 2
        || parts[2].len() != 2
        || !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("Invalid --date '{raw}': expected YYYY-MM-DD");
    }
    Ok(trimmed.to_owned())
}

fn is_verified_hex_revision(rev: &str) -> bool {
    let trimmed = rev.trim();
    (trimmed.len() == 40 || trimmed.len() == 64) && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_verified_code_digest(source_revision: Option<&str>) -> Result<String> {
    if let Some(rev) = source_revision
        .map(str::trim)
        .filter(|r| is_verified_hex_revision(r))
    {
        let low = rev.to_ascii_lowercase();
        return if low.len() == 64 {
            Ok(low)
        } else {
            Ok(sha256_hex(format!("git:{low}").as_bytes()))
        };
    }
    bail!(
        "Refusing --push-foundry from an unbound build (MONDAY_SOURCE_REVISION='{}'); compile with MONDAY_SOURCE_REVISION=<40-char-git-sha>",
        source_revision.unwrap_or("unbound-source-revision")
    )
}

fn count_actionable_signals(games: &[GameScanReport]) -> usize {
    games
        .iter()
        .flat_map(|g| [&g.away_report, &g.home_report])
        .filter(|side| {
            let has_two_sided = matches!(
                (side.poly_best_bid, side.poly_best_ask),
                (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0
            );
            has_two_sided
                && matches!(
                    side.action,
                    ExecutionAction::MakerZeroFeeBid | ExecutionAction::TakerShockSnipe
                )
        })
        .count()
}

async fn execute_single_scan(
    client: &NbaMarketDataClient,
    spec: &NbaCrossMarketSpec,
    args: &ScanArgs,
    state_lock: &StateDirWriterLock,
    mut daemon_runtime: Option<(&AdaptiveCadenceConfig, &mut DaemonRuntimeState)>,
) -> Result<(CliRunSummary, Option<AdaptiveCadenceDecision>)> {
    let cycle_started = tokio::time::Instant::now();
    let bound_code_digest = if args.push_foundry {
        Some(resolve_verified_code_digest(option_env!(
            "MONDAY_SOURCE_REVISION"
        ))?)
    } else {
        None
    };

    let date_iso = match &args.date {
        Some(d) => validate_date_iso(d)?,
        None => boundary_utc_now().1,
    };

    let (poly_games, kalshi_by_pair, espn_ctx) = match client.fetch_all_for_date(&date_iso).await {
        Ok(fetched) => fetched,
        Err(fetch_err) => {
            let (failure_utc_ms, _) = boundary_utc_now();
            let ledger_res = if let Some((_, ref mut rt)) = daemon_runtime {
                persist_acquisition_failure_cancel_locked_cached(
                    state_lock,
                    &date_iso,
                    spec,
                    &format!("{fetch_err:#}"),
                    failure_utc_ms,
                    &mut rt.ledger_watermark,
                )
            } else {
                persist_acquisition_failure_cancel_locked(
                    state_lock,
                    &date_iso,
                    spec,
                    &format!("{fetch_err:#}"),
                    failure_utc_ms,
                )
            };
            ledger_res.with_context(|| {
                format!(
                    "acquisition failed ({fetch_err:#}) and fail-closed quote cancellation persistence also failed"
                )
            })?;
            if let Some(tape_dir) = &args.record_l2_tape {
                let tape_res = if let Some((_, ref mut rt)) = daemon_runtime {
                    persist_l2_tape_acquisition_failure_cancel_cached(
                        tape_dir,
                        &date_iso,
                        failure_utc_ms,
                        &format!("{fetch_err:#}"),
                        &mut rt.tape_watermark,
                    )
                } else {
                    persist_l2_tape_acquisition_failure_cancel(
                        tape_dir,
                        &date_iso,
                        failure_utc_ms,
                        &format!("{fetch_err:#}"),
                    )
                };
                tape_res.with_context(|| {
                    format!(
                        "acquisition failed ({fetch_err:#}) and fail-closed L2 tape quote cancellation also failed"
                    )
                })?;
            }
            return Err(fetch_err);
        }
    };
    let (captured_utc_ms, _) = boundary_utc_now();
    let observed_iso = chrono::DateTime::<Utc>::from_timestamp_millis(captured_utc_ms)
        .context("invalid captured_utc_ms timestamp")?
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let mut current_game_phases: BTreeMap<String, InPlayShadowPhase> = BTreeMap::new();
    for pg in &poly_games {
        let pair = (pg.away_team.clone(), pg.home_team.clone());
        let eg = espn_ctx.games_by_pair.get(&pair);
        let phase =
            classify_inplay_shadow_phase(pg, eg, captured_utc_ms, spec.tipoff_freeze_seconds);
        current_game_phases.insert(pg.slug.clone(), phase);
    }

    let (cadence_decision, push_foundry_now) = match daemon_runtime.as_mut() {
        Some((cfg, rt)) => {
            let decision = compute_adaptive_cadence(
                captured_utc_ms,
                &current_game_phases,
                &mut rt.cadence,
                cfg,
            );
            let push_now = should_push_foundry_this_cycle(
                bound_code_digest.is_some(),
                captured_utc_ms,
                rt.cadence.last_foundry_attempt_ms,
                decision.critical_phase_transition,
                cfg.foundry_push_interval_secs,
            );
            (Some(decision), push_now)
        }
        None => (None, bound_code_digest.is_some()),
    };
    let foundry_push_throttled = bound_code_digest.is_some() && !push_foundry_now;

    let (inplay_subgraphs, team_q4_priors) =
        client.resolve_inplay_ontology_context(&date_iso).await;
    let current_ledger = if let Some((_, ref mut rt)) = daemon_runtime {
        load_replayed_shadow_ledger_locked_cached(state_lock, spec, &mut rt.ledger_watermark)?
    } else {
        load_replayed_shadow_ledger_locked(state_lock, spec)?
    };

    let mut reports = Vec::with_capacity(poly_games.len());
    for pg in &poly_games {
        let pair = (pg.away_team.clone(), pg.home_team.clone());
        let kg = kalshi_by_pair.get(&pair);
        let eg = espn_ctx.games_by_pair.get(&pair);
        let away_out = espn_ctx.verified_out_count(&pg.away_team);
        let home_out = espn_ctx.verified_out_count(&pg.home_team);
        let away_key = format!("{}:{}", pg.slug, pg.away_team);
        let home_key = format!("{}:{}", pg.slug, pg.home_team);
        let mut rep = evaluate_aligned_game(
            &AlignedGameInput {
                poly: pg,
                kalshi: kg,
                espn: eg,
                away_out_count: away_out,
                home_out_count: home_out,
                existing_filled_game_usd: current_ledger.game_filled_usd(&pg.slug),
                existing_away_filled_usd: current_ledger.quote_filled_usd(&away_key),
                existing_home_filled_usd: current_ledger.quote_filled_usd(&home_key),
                existing_away_open_usd: current_ledger.quote_open_usd(&pg.slug, &pg.away_team),
                existing_home_open_usd: current_ledger.quote_open_usd(&pg.slug, &pg.home_team),
                now_utc_ms: captured_utc_ms,
            },
            spec,
        );
        rep.event_checkpoint = Some(build_event_checkpoint_for_game(
            &BuildEventCheckpointInput {
                away_team: &pg.away_team,
                home_team: &pg.home_team,
                clock_window: rep.clock_window,
                poly_venue_settled: rep.poly_venue_settled,
                espn: eg,
                inplay_subgraph: inplay_subgraphs.get(&pair),
                pit_priors_verified: team_q4_priors.is_some(),
                away_prior: team_q4_priors.as_ref().and_then(|m| m.get(&pg.away_team)),
                home_prior: team_q4_priors.as_ref().and_then(|m| m.get(&pg.home_team)),
                observed_iso: &observed_iso,
            },
        ));
        reports.push(rep);
    }

    print_scan_table(&date_iso, &reports);

    let (frame, ledger, frame_count) = if let Some((_, ref mut rt)) = daemon_runtime {
        persist_scan_frame_and_ledger_locked_cached(
            state_lock,
            &date_iso,
            spec,
            reports,
            captured_utc_ms,
            &mut rt.ledger_watermark,
        )?
    } else {
        persist_scan_frame_and_ledger_locked(
            state_lock,
            &date_iso,
            spec,
            reports,
            captured_utc_ms,
        )?
    };

    let game_count = frame.games.len();
    let actionable_signals = count_actionable_signals(&frame.games);
    let open_maker_quotes = ledger.open_maker_quotes.len();
    let filled_positions = ledger.filled_positions.len();

    println!(
        "Summary: {game_count} aligned Polymarket games | {actionable_signals} cost-matched Shadow signals | frame_sha256={} | open_makers={open_maker_quotes} | filled={filled_positions}",
        &frame.frame_sha256[0..16],
    );

    // Acquisition, enrichment and local persistence consume the same decision window.
    let decision_deadline = cycle_started + Duration::from_secs(
        cadence_decision.as_ref().map_or(60, |d| d.next_interval_secs.clamp(1, 60)),
    );
    let mut deferred_foundry_err: Option<anyhow::Error> = None;
    let (shadow_etl_receipt, foundry_push) = if let (true, Some(code_digest)) =
        (push_foundry_now, bound_code_digest.as_deref())
    {
        if let Some((_, ref mut rt)) = daemon_runtime {
            // A failed or interrupted admission consumes the routine slot too.
            rt.cadence.last_foundry_attempt_ms = Some(captured_utc_ms);
        }
        let foundry_attempt: Result<(ShadowEtlReceipt, FoundryPushReceipt)> = async {
            let (projection_now_ms, _) = boundary_utc_now();
            let built = build_monday_v3_batches(&ProjectionBuildInput {
                options: args.projection,
                frame: &frame,
                ledger: &ledger,
                frame_count,
                code_digest,
                now_utc_ms: projection_now_ms.max(captured_utc_ms),
                max_stale_ms: DEFAULT_MAX_STALE_MS,
            })?;
            let etl_target_dir = args
                .etl_dir
                .clone()
                .unwrap_or_else(|| args.state_dir.join("shadow-etl"));
            let etl_receipt = write_shadow_etl_snapshot(&built, &etl_target_dir)?;
            let token_path = args
                .token_file
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--push-foundry requires --token-file <path>"))?;
            let token = fs::read_to_string(token_path)
                .with_context(|| format!("failed reading --token-file {}", token_path.display()))?;
            let target = FoundryTargetConfig {
                foundry_url: args.foundry_url.clone(),
                bearer_token: token.trim().to_owned(),
                organization: args.org.clone(),
                ontology: args.ontology.clone(),
            };
            let receipt = push_projection_to_foundry_locked(
                &target,
                &built,
                Some(state_lock),
                daemon_runtime.as_mut().map(|(_, rt)| &mut rt.relate_cache),
                captured_utc_ms,
                decision_deadline,
            )
            .await?;
            Ok((etl_receipt, receipt))
        }
        .await;

        match foundry_attempt {
            Ok((etl_receipt, receipt)) => {
                if let Some(tape_dir) = &args.record_l2_tape {
                    if let Some((_, ref mut rt)) = daemon_runtime {
                        revoke_unapproved_ontology_dead_ball_quotes_cached(
                            tape_dir,
                            &receipt.ontology_inplay_decisions,
                            captured_utc_ms,
                            &mut rt.tape_watermark,
                        )?;
                    } else {
                        revoke_unapproved_ontology_dead_ball_quotes(
                            tape_dir,
                            &receipt.ontology_inplay_decisions,
                            captured_utc_ms,
                        )?;
                    }
                }
                (Some(etl_receipt), Some(receipt))
            }
            Err(push_err) => {
                if let Some(tape_dir) = &args.record_l2_tape {
                    let revoke_res = if let Some((_, ref mut rt)) = daemon_runtime {
                        revoke_unapproved_ontology_dead_ball_quotes_cached(
                            tape_dir,
                            &[],
                            captured_utc_ms,
                            &mut rt.tape_watermark,
                        )
                    } else {
                        revoke_unapproved_ontology_dead_ball_quotes(tape_dir, &[], captured_utc_ms)
                    };
                    revoke_res.with_context(|| {
                        format!(
                            "Foundry push failed ({push_err:#}) and revoking resting Ontology dead-ball quotes also failed"
                        )
                    })?;
                }
                deferred_foundry_err = Some(push_err);
                (None, None)
            }
        }
    } else if let Some(etl_target_dir) = &args.etl_dir {
        let (projection_now_ms, _) = boundary_utc_now();
        let built = build_monday_v3_batches(&ProjectionBuildInput {
            options: args.projection,
            frame: &frame,
            ledger: &ledger,
            frame_count,
            code_digest: &frame.spec_sha256,
            now_utc_ms: projection_now_ms.max(captured_utc_ms),
            max_stale_ms: DEFAULT_MAX_STALE_MS,
        })?;
        let etl_receipt = write_shadow_etl_snapshot(&built, etl_target_dir)?;
        (Some(etl_receipt), None)
    } else {
        (None, None)
    };

    let l2_tape_frame_sha256 = if let Some(tape_dir) = &args.record_l2_tape {
        let tape_records: Vec<NbaL2GameTapeRecord> = poly_games
            .iter()
            .map(|pg| {
                let pair = (pg.away_team.clone(), pg.home_team.clone());
                let kg = kalshi_by_pair.get(&pair);
                let eg = espn_ctx.games_by_pair.get(&pair);
                NbaL2GameTapeRecord::build(
                    pg,
                    kg,
                    eg,
                    captured_utc_ms,
                    spec.tipoff_freeze_seconds,
                    DEFAULT_L2_TAPE_DEPTH,
                )
            })
            .collect();
        let (tape_frame, tape_state) = if let Some((_, ref mut rt)) = daemon_runtime {
            persist_l2_tape_frame_cached(
                tape_dir,
                &date_iso,
                captured_utc_ms,
                tape_records,
                &mut rt.tape_watermark,
            )?
        } else {
            persist_l2_tape_frame(tape_dir, &date_iso, captured_utc_ms, tape_records)?
        };
        println!(
            "L2 tape recorded: games={} frame={} fills={} resting_dip_quotes={}",
            tape_frame.games.len(),
            &tape_frame.frame_sha256[0..16],
            tape_state.shadow_fills.len(),
            tape_state.resting_dip_quotes.len(),
        );
        Some(tape_frame.frame_sha256)
    } else {
        None
    };

    if let Some(push_err) = deferred_foundry_err {
        return Err(push_err);
    }

    if let (Some(receipt), Some(etl_receipt)) = (&foundry_push, &shadow_etl_receipt) {
        let armed_inplay_quotes = if let Some(tape_dir) = &args.record_l2_tape {
            if !receipt.ontology_inplay_decisions.is_empty()
                && tokio::time::Instant::now() >= decision_deadline
            {
                if let Some((_, ref mut rt)) = daemon_runtime {
                    revoke_unapproved_ontology_dead_ball_quotes_cached(
                        tape_dir, &[], captured_utc_ms, &mut rt.tape_watermark,
                    )?;
                } else {
                    revoke_unapproved_ontology_dead_ball_quotes(tape_dir, &[], captured_utc_ms)?;
                }
                bail!("NBA quote approval expired during L2 persistence");
            }
            if let Some((_, ref mut rt)) = daemon_runtime {
                arm_ontology_adjudicated_dead_ball_quotes_cached(
                    tape_dir,
                    &receipt.ontology_inplay_decisions,
                    captured_utc_ms,
                    &mut rt.tape_watermark,
                )?
            } else {
                arm_ontology_adjudicated_dead_ball_quotes(
                    tape_dir,
                    &receipt.ontology_inplay_decisions,
                    captured_utc_ms,
                )?
            }
        } else {
            0
        };
        if let Some((_, ref mut rt)) = daemon_runtime {
            rt.cadence.last_foundry_success_ms = Some(captured_utc_ms);
        }
        println!(
            "Foundry MondayV3 {ONTOLOGY_VERSION} push ok: live_batches={} timeseries={} relate_chunks={} inplay_ontology_decisions={} armed_deadball_quotes={} | shadow_etl_sources={} digest={}",
            receipt.submitted_batches.len(),
            receipt.time_series_ingested,
            receipt.relate_chunks_applied,
            receipt.ontology_inplay_decisions.len(),
            armed_inplay_quotes,
            etl_receipt.redirected_source_count,
            &etl_receipt.snapshot_digest[0..16],
        );
    }

    let game_phases_str: BTreeMap<String, String> = current_game_phases
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().to_owned()))
        .collect();

    let summary = CliRunSummary {
        producer: "polymarket-nba-cross-market",
        source_revision: BUILD_SOURCE_REVISION,
        date_iso,
        captured_utc_ms,
        frame_sha256: frame.frame_sha256,
        frame_count,
        game_count,
        actionable_signals,
        open_maker_quotes,
        filled_positions,
        cadence_regime: cadence_decision
            .as_ref()
            .map_or_else(|| "single_scan".to_owned(), |d| d.regime.to_owned()),
        next_interval_secs: cadence_decision.as_ref().map(|d| d.next_interval_secs),
        game_phases: game_phases_str,
        foundry_push_throttled,
        last_foundry_attempt_ms: daemon_runtime.as_ref().map_or_else(
            || foundry_push.as_ref().map(|_| captured_utc_ms),
            |(_, rt)| rt.cadence.last_foundry_attempt_ms,
        ),
        last_foundry_success_ms: daemon_runtime.as_ref().map_or_else(
            || foundry_push.as_ref().map(|_| captured_utc_ms),
            |(_, rt)| rt.cadence.last_foundry_success_ms,
        ),
        l2_tape_frame_sha256,
        shadow_etl_receipt,
        foundry_push,
    };

    if let Some(out_path) = &args.output_json {
        write_json_atomic(out_path, &summary, WritePolicy::default())
            .with_context(|| format!("failed writing --output-json {}", out_path.display()))?;
    }

    Ok((summary, cadence_decision))
}

fn print_scan_table(date_iso: &str, games: &[GameScanReport]) {
    println!(
        "Monday Rust NBA Cross-Market Scan | Date={date_iso} | Games={}",
        games.len()
    );
    println!(
        "{:<9} | {:<4} | {:<11} | {:<14} | {:<6} | {:<6} | {:<6} | {:<5} | {:<7} | {:<7} | {:<7} | Action",
        "Matchup",
        "Side",
        "PolyBid/Ask",
        "Depth3($B/$A)",
        "Kalshi",
        "Bookie",
        "BPI",
        "Out",
        "L2Fair",
        "NetTkr",
        "NetMkr"
    );
    for g in games {
        let matchup = format!("{}@{}", g.away_team, g.home_team);
        let fmt_cnt = |c: Option<u32>| c.map_or_else(|| "?".to_owned(), |n| n.to_string());
        let out_pair = format!(
            "{}/{}",
            fmt_cnt(g.away_out_count),
            fmt_cnt(g.home_out_count)
        );
        for side in [&g.away_report, &g.home_report] {
            let ba = match (side.poly_best_bid, side.poly_best_ask) {
                (Some(b), Some(a)) => format!("{b:.2}/{a:.2}"),
                _ => "  -/-  ".to_owned(),
            };
            let depth = format!(
                "{:>6.0}/{:<7.0}",
                side.poly_top3_bid_usd, side.poly_top3_ask_usd
            );
            let fmt_opt =
                |v: Option<f64>| v.map_or_else(|| "  -   ".to_owned(), |x| format!("{x:.4}"));
            let fmt_edge =
                |v: Option<f64>| v.map_or_else(|| "   -   ".to_owned(), |x| format!("{x:+.4}"));
            let action_str = if side.recommended_usd > 0.0 {
                format!("{} (${:.0})", side.action.as_str(), side.recommended_usd)
            } else {
                side.action.as_str().to_owned()
            };
            println!(
                "{matchup:<9} | {:<4} | {ba:<11} | {depth:<14} | {:<6} | {:<6} | {:<6} | {out_pair:<5} | {:<7} | {:<7} | {:<7} | {action_str}",
                side.team,
                fmt_opt(side.kalshi_mid),
                fmt_opt(side.sportsbook_prob),
                fmt_opt(side.bpi_prob),
                fmt_opt(side.fair_prob_l2),
                fmt_edge(side.net_taker_edge),
                fmt_edge(side.net_maker_edge),
            );
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    install_tls_crypto_provider();

    let spec = NbaCrossMarketSpec::default();
    if let Err(err) = spec.validate() {
        eprintln!("Invalid NbaCrossMarketSpec: {err:#}");
        std::process::exit(1);
    }

    let client = match NbaMarketDataClient::new() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Failed to initialize NbaMarketDataClient: {err:#}");
            std::process::exit(1);
        }
    };

    match cli.command {
        Command::Scan(args) => {
            let state_lock = match StateDirWriterLock::try_acquire(&args.state_dir) {
                Ok(lock) => lock,
                Err(err) => {
                    eprintln!("polymarket-nba-cross-market state_dir lock failed: {err:#}");
                    std::process::exit(1);
                }
            };
            if let Err(err) = execute_single_scan(&client, &spec, &args, &state_lock, None).await {
                eprintln!("polymarket-nba-cross-market scan failed: {err:#}");
                std::process::exit(1);
            }
        }
        Command::Daemon(daemon_args) => {
            let state_lock = match StateDirWriterLock::try_acquire(&daemon_args.scan.state_dir) {
                Ok(lock) => lock,
                Err(err) => {
                    eprintln!("polymarket-nba-cross-market daemon state_dir lock failed: {err:#}");
                    std::process::exit(1);
                }
            };
            let cadence_cfg = AdaptiveCadenceConfig::from(&daemon_args);
            let mut daemon_runtime = DaemonRuntimeState::default();
            let mut cycle = 0usize;
            loop {
                cycle += 1;
                let cycle_started = std::time::Instant::now();
                daemon_runtime.cadence.next_interval_secs = None;
                let target_sleep_secs = match execute_single_scan(
                    &client,
                    &spec,
                    &daemon_args.scan,
                    &state_lock,
                    Some((&cadence_cfg, &mut daemon_runtime)),
                )
                .await
                {
                    Ok((summary, Some(decision))) => {
                        let elapsed_secs = cycle_started.elapsed().as_secs();
                        let paced_sleep =
                            compute_paced_sleep_secs(decision.next_interval_secs, elapsed_secs);
                        println!(
                            "Adaptive cadence: regime={} target={}s elapsed={}s next_sleep={}s foundry_throttled={} critical_transition={}",
                            decision.regime,
                            decision.next_interval_secs,
                            elapsed_secs,
                            paced_sleep,
                            summary.foundry_push_throttled,
                            decision.critical_phase_transition,
                        );
                        paced_sleep
                    }
                    Ok((_, None)) => compute_paced_sleep_secs(
                        cadence_cfg.calm_interval_secs,
                        cycle_started.elapsed().as_secs(),
                    ),
                    Err(err) => {
                        eprintln!("daemon cycle {cycle} error: {err:#}");
                        compute_paced_sleep_secs(
                            daemon_runtime
                                .cadence
                                .next_interval_secs
                                .unwrap_or(cadence_cfg.calm_interval_secs),
                            cycle_started.elapsed().as_secs(),
                        )
                    }
                };
                if daemon_args.max_cycles > 0 && cycle >= daemon_args.max_cycles {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(target_sleep_secs)) => {}
                    _ = tokio::signal::ctrl_c() => {
                        eprintln!("Received shutdown signal; exiting cleanly.");
                        break;
                    }
                }
            }
        }
        Command::VerifyTape(vt_args) => match verify_l2_tape_chain(&vt_args.tape_dir) {
            Ok((summary, _)) => match serde_json::to_string_pretty(&summary) {
                Ok(s) => println!("{s}"),
                Err(err) => {
                    eprintln!("failed serializing tape summary: {err:#}");
                    std::process::exit(1);
                }
            },
            Err(err) => {
                eprintln!("L2 tape verification failed: {err:#}");
                std::process::exit(1);
            }
        },
        Command::VerifyShockTape(vs_args) => match verify_shock_tape_chain(&vs_args.shock_dir) {
            Ok(summary) => match serde_json::to_string_pretty(&summary) {
                Ok(s) => println!("{s}"),
                Err(err) => {
                    eprintln!("failed serializing shock tape summary: {err:#}");
                    std::process::exit(1);
                }
            },
            Err(err) => {
                eprintln!("Shock tape verification failed: {err:#}");
                std::process::exit(1);
            }
        },
        Command::WatchShocks(ws_args) => {
            let date_override = match ws_args.date.as_deref() {
                Some(raw) => match validate_date_iso(raw) {
                    Ok(d) => Some(d),
                    Err(err) => {
                        eprintln!("Invalid --date: {err:#}");
                        std::process::exit(1);
                    }
                },
                None => None,
            };
            let bluesky_handles: Vec<String> = match ws_args.bluesky_handles.as_deref() {
                Some(raw) => raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                None => DEFAULT_BLUESKY_HANDLES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            };
            let x_bearer_token = match ws_args.x_bearer_token_file.as_ref() {
                Some(path) => match fs::read_to_string(path) {
                    Ok(raw) => {
                        let trimmed = raw.trim().to_owned();
                        if trimmed.is_empty() {
                            eprintln!("--x-bearer-token-file {} is empty", path.display());
                            std::process::exit(1);
                        }
                        Some(trimmed)
                    }
                    Err(err) => {
                        eprintln!(
                            "Failed reading --x-bearer-token-file {}: {err:#}",
                            path.display()
                        );
                        std::process::exit(1);
                    }
                },
                None => None,
            };
            let foundry_config = if ws_args.push_foundry {
                let code_digest = match resolve_verified_code_digest(option_env!(
                    "MONDAY_SOURCE_REVISION"
                )) {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("watch-shocks --push-foundry rejected: {err:#}");
                        std::process::exit(1);
                    }
                };
                let token_file = match ws_args.token_file {
                    Some(p) => p,
                    None => {
                        eprintln!("watch-shocks --push-foundry requires --token-file <path>");
                        std::process::exit(1);
                    }
                };
                Some(ShockFoundryConfig {
                    event_checkpoints: ws_args.push_foundry_event_checkpoints,
                    foundry_url: ws_args.foundry_url,
                    token_file,
                    organization: ws_args.org,
                    ontology: ws_args.ontology,
                    code_digest,
                })
            } else {
                None
            };
            let cfg = ShockWatchConfig {
                shock_dir: ws_args.shock_dir,
                rapm_table_path: ws_args.rapm_table,
                date_override,
                kalshi_poll_secs: ws_args.kalshi_poll_secs,
                min_kalshi_shock_bps: ws_args.min_kalshi_shock_bps,
                shock_lookback_ms: 30_000,
                min_lag_net_edge_bps: ws_args.min_lag_net_edge_bps,
                min_rapm_net_edge_prob: ws_args.min_rapm_net_edge_prob,
                min_fillable_usd: ws_args.min_fillable_usd,
                tipoff_freeze_secs: ws_args.tipoff_freeze_secs,
                max_poly_ws_age_ms: 30_000,
                bluesky_handles,
                x_bearer_token,
                max_runtime_secs: ws_args.max_runtime_secs,
                source_revision: BUILD_SOURCE_REVISION.to_owned(),
                foundry_config,
            };
            match run_subsecond_shock_watcher(&client, &cfg).await {
                Ok(status) => {
                    if let Ok(s) = serde_json::to_string_pretty(&status) {
                        println!("{s}");
                    }
                }
                Err(err) => {
                    eprintln!("polymarket-nba-cross-market watch-shocks failed: {err:#}");
                    std::process::exit(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_adaptive_cadence, compute_paced_sleep_secs, resolve_verified_code_digest,
        should_push_foundry_this_cycle, validate_date_iso, AdaptiveCadenceConfig,
        AdaptiveCadenceState, Cli, Command,
    };
    use chrono::TimeZone;
    use clap::Parser;
    use hft_collector::nba_cross_market::{
        l2_inplay_tape::InPlayShadowPhase,
        spec::{default_nba_slate_date_iso, default_nba_slate_date_pair_iso},
    };
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn failed_admission_consumes_180s_slot_but_real_phase_edges_bypass_it() {
        let mut state = AdaptiveCadenceState {
            last_foundry_attempt_ms: Some(1_000),
            ..Default::default()
        };
        let cfg = AdaptiveCadenceConfig {
            calm_interval_secs: 60,
            deadball_interval_secs: 10,
            live_interval_secs: 20,
            post_deadball_hold_secs: 300,
            foundry_push_interval_secs: 180,
        };
        let mut phases = BTreeMap::from([("game".to_owned(), InPlayShadowPhase::InPlayLiveActive)]);
        for now in [11_000, 61_000, 121_000, 180_999] {
            let decision = compute_adaptive_cadence(now, &phases, &mut state, &cfg);
            assert!(!should_push_foundry_this_cycle(
                true,
                now,
                state.last_foundry_attempt_ms,
                decision.critical_phase_transition,
                cfg.foundry_push_interval_secs
            ));
        }
        assert!(state.last_foundry_success_ms.is_none());
        assert!(should_push_foundry_this_cycle(
            true,
            181_000,
            state.last_foundry_attempt_ms,
            false,
            180
        ));
        phases.insert("game".to_owned(), InPlayShadowPhase::TipoffFreezeCancel);
        let edge = compute_adaptive_cadence(181_001, &phases, &mut state, &cfg);
        assert!(should_push_foundry_this_cycle(
            true,
            181_001,
            Some(181_000),
            edge.critical_phase_transition,
            180
        ));
        assert_eq!(state.next_interval_secs, Some(10));
        assert!(
            !compute_adaptive_cadence(191_001, &phases, &mut state, &cfg).critical_phase_transition
        );
        phases.clear();
        assert!(
            compute_adaptive_cadence(201_001, &phases, &mut state, &cfg).critical_phase_transition
        );
        assert!(!should_push_foundry_this_cycle(
            false, 201_001, None, true, 180
        ));
    }

    #[test]
    fn adaptive_cadence_accelerates_on_deadball_holds_5m_tail_and_bypasses_foundry_throttle() {
        let cfg = AdaptiveCadenceConfig {
            calm_interval_secs: 60,
            deadball_interval_secs: 10,
            live_interval_secs: 20,
            post_deadball_hold_secs: 300,
            foundry_push_interval_secs: 60,
        };
        let mut st = AdaptiveCadenceState::default();
        let t0 = 1_798_200_000_000i64;

        // 1. Calm pre-game -> 60s cadence, first cycle pushes to Foundry
        let mut phases = BTreeMap::from([(
            "nba-sas-nyk-2026-12-25".to_owned(),
            InPlayShadowPhase::PreGameObserving,
        )]);
        let d0 = compute_adaptive_cadence(t0, &phases, &mut st, &cfg);
        assert_eq!(d0.regime, "calm");
        assert_eq!(d0.next_interval_secs, 60);
        assert!(!d0.critical_phase_transition);
        assert!(should_push_foundry_this_cycle(
            true,
            t0,
            st.last_foundry_attempt_ms,
            d0.critical_phase_transition,
            cfg.foundry_push_interval_secs
        ));
        st.last_foundry_attempt_ms = Some(t0);

        // 2. Game enters dead-ball 15s later -> 10s burst AND bypasses 60s Foundry throttle!
        phases.insert(
            "nba-sas-nyk-2026-12-25".to_owned(),
            InPlayShadowPhase::InPlayDeadBallIntermission,
        );
        let t1 = t0 + 15_000;
        let d1 = compute_adaptive_cadence(t1, &phases, &mut st, &cfg);
        assert_eq!(d1.regime, "deadball_hf_burst");
        assert_eq!(d1.next_interval_secs, 10);
        assert!(d1.critical_phase_transition);
        assert!(should_push_foundry_this_cycle(
            true,
            t1,
            st.last_foundry_attempt_ms,
            d1.critical_phase_transition,
            cfg.foundry_push_interval_secs
        ));
        st.last_foundry_attempt_ms = Some(t1);

        // 3. 10s later still in dead-ball -> keeps 10s L2 burst, throttles routine Foundry push
        let t2 = t1 + 10_000;
        let d2 = compute_adaptive_cadence(t2, &phases, &mut st, &cfg);
        assert_eq!(d2.regime, "deadball_hf_burst");
        assert_eq!(d2.next_interval_secs, 10);
        assert!(!d2.critical_phase_transition);
        assert!(!should_push_foundry_this_cycle(
            true,
            t2,
            st.last_foundry_attempt_ms,
            d2.critical_phase_transition,
            cfg.foundry_push_interval_secs
        ));

        // 4. 10s later resumes live play -> immediate Foundry push to revoke quotes, AND holds 10s tail!
        phases.insert(
            "nba-sas-nyk-2026-12-25".to_owned(),
            InPlayShadowPhase::InPlayLiveActive,
        );
        let t3 = t2 + 10_000;
        let d3 = compute_adaptive_cadence(t3, &phases, &mut st, &cfg);
        assert_eq!(d3.regime, "post_deadball_hold_burst");
        assert_eq!(d3.next_interval_secs, 10);
        assert!(d3.critical_phase_transition);
        assert!(should_push_foundry_this_cycle(
            true,
            t3,
            st.last_foundry_attempt_ms,
            d3.critical_phase_transition,
            cfg.foundry_push_interval_secs
        ));
        st.last_foundry_attempt_ms = Some(t3);

        // 5. After 300s hold expires while still live -> transitions to 20s inplay_live_fast
        let t4 = t2 + 310_000;
        let d4 = compute_adaptive_cadence(t4, &phases, &mut st, &cfg);
        assert_eq!(d4.regime, "inplay_live_fast");
        assert_eq!(d4.next_interval_secs, 20);
        assert!(should_push_foundry_this_cycle(
            true,
            t4,
            st.last_foundry_attempt_ms,
            d4.critical_phase_transition,
            cfg.foundry_push_interval_secs
        ));
    }

    #[test]
    fn nba_cross_market_projection_flags_require_explicit_opt_in() {
        let cli = Cli::try_parse_from([
            "collector",
            "daemon",
            "--state-dir",
            "state",
            "--push-foundry",
            "--push-foundry-timeseries",
            "--push-foundry-market-quotes",
            "--push-foundry-event-checkpoints",
        ])
        .unwrap();
        let Command::Daemon(args) = cli.command else {
            panic!("expected daemon");
        };
        assert!(args.scan.projection.timeseries);
        assert!(args.scan.projection.market_quotes);
        assert!(args.scan.projection.event_checkpoints);
        let cli = Cli::try_parse_from([
            "collector",
            "watch-shocks",
            "--shock-dir",
            "shock",
            "--rapm-table",
            "rapm.json",
            "--push-foundry",
            "--push-foundry-event-checkpoints",
        ])
        .unwrap();
        let Command::WatchShocks(args) = cli.command else {
            panic!("expected watcher");
        };
        assert!(args.push_foundry_event_checkpoints);
    }

    #[test]
    fn parses_scan_and_daemon_subcommands_and_enforces_bound_code_digest() {
        let cli = Cli::try_parse_from([
            "polymarket-nba-cross-market",
            "scan",
            "--date",
            "2026-12-23",
            "--state-dir",
            "/tmp/nba-rust-shadow",
            "--push-foundry",
            "--token-file",
            "/tmp/operator.tok",
            "--record-l2-tape",
            "/tmp/nba-l2-tape",
        ])
        .expect("valid scan args");
        match cli.command {
            Command::Scan(args) => {
                assert_eq!(args.date.as_deref(), Some("2026-12-23"));
                assert_eq!(args.state_dir, PathBuf::from("/tmp/nba-rust-shadow"));
                assert_eq!(args.record_l2_tape, Some(PathBuf::from("/tmp/nba-l2-tape")));
                assert!(args.push_foundry);
                assert!(!args.projection.event_checkpoints);
                assert!(!args.projection.timeseries);
                assert!(!args.projection.market_quotes);
            }
            Command::Daemon(_)
            | Command::VerifyTape(_)
            | Command::WatchShocks(_)
            | Command::VerifyShockTape(_) => panic!("expected Scan"),
        }

        let vt = Cli::try_parse_from([
            "polymarket-nba-cross-market",
            "verify-tape",
            "--tape-dir",
            "/tmp/nba-l2-tape",
        ])
        .expect("valid verify-tape args");
        match vt.command {
            Command::VerifyTape(args) => {
                assert_eq!(args.tape_dir, PathBuf::from("/tmp/nba-l2-tape"));
            }
            Command::Scan(_)
            | Command::Daemon(_)
            | Command::WatchShocks(_)
            | Command::VerifyShockTape(_) => panic!("expected VerifyTape"),
        }

        let ws = Cli::try_parse_from([
            "polymarket-nba-cross-market",
            "watch-shocks",
            "--shock-dir",
            "/tmp/nba-shock-shadow",
            "--rapm-table",
            "/tmp/rapm.json",
            "--kalshi-poll-secs",
            "2",
            "--max-runtime-secs",
            "30",
            "--push-foundry",
            "--foundry-url",
            "http://127.0.0.1:4780",
            "--token-file",
            "/tmp/foundry.tok",
            "--org",
            "monday",
            "--ontology",
            "MondayV3",
        ])
        .expect("valid watch-shocks args");
        match ws.command {
            Command::WatchShocks(args) => {
                assert_eq!(args.shock_dir, PathBuf::from("/tmp/nba-shock-shadow"));
                assert_eq!(args.rapm_table, PathBuf::from("/tmp/rapm.json"));
                assert_eq!(args.kalshi_poll_secs, 2);
                assert_eq!(args.max_runtime_secs, 30);
                assert!(args.push_foundry);
                assert!(!args.push_foundry_event_checkpoints);
                assert_eq!(args.foundry_url, "http://127.0.0.1:4780");
                assert_eq!(args.token_file, Some(PathBuf::from("/tmp/foundry.tok")));
                assert_eq!(args.org, "monday");
                assert_eq!(args.ontology, "MondayV3");
            }
            _ => panic!("expected WatchShocks"),
        }

        assert!(validate_date_iso("2026-12-23").is_ok());
        assert!(validate_date_iso("2026/12/23").is_err());

        assert!(
            resolve_verified_code_digest(None).is_err(),
            "unbound build must be rejected for --push-foundry"
        );
        assert!(resolve_verified_code_digest(Some("unbound-source-revision")).is_err());
        let bound = resolve_verified_code_digest(Some("3e8184241887a86438264f7b0a10e07674364f2b"))
            .expect("40-char git SHA allowed");
        assert_eq!(bound.len(), 64);
    }

    #[test]
    fn nba_slate_date_stays_on_us_eastern_day_across_utc_midnight_and_paces_sleep() {
        // 2026-12-26 23:59 UTC (18:59 EST) -> still 2026-12-26
        let before_midnight = chrono::Utc
            .with_ymd_and_hms(2026, 12, 26, 23, 59, 0)
            .unwrap();
        assert_eq!(default_nba_slate_date_iso(before_midnight), "2026-12-26");

        // 2026-12-27 00:01 UTC (19:01 EST, evening tipoffs!) -> MUST stay 2026-12-26
        let evening_tip = chrono::Utc
            .with_ymd_and_hms(2026, 12, 27, 0, 1, 0)
            .unwrap();
        assert_eq!(default_nba_slate_date_iso(evening_tip), "2026-12-26");
        assert_eq!(
            default_nba_slate_date_pair_iso(evening_tip),
            ("2026-12-26".to_owned(), "2026-12-27".to_owned())
        );

        // 2026-12-27 06:59 UTC (01:59 EST, late West Coast OT) -> still 2026-12-26
        let late_west = chrono::Utc
            .with_ymd_and_hms(2026, 12, 27, 6, 59, 59)
            .unwrap();
        assert_eq!(default_nba_slate_date_iso(late_west), "2026-12-26");

        // 2026-12-27 07:00 UTC (02:00 EST, overnight dead window) -> rolls over to 2026-12-27
        let rollover = chrono::Utc
            .with_ymd_and_hms(2026, 12, 27, 7, 0, 0)
            .unwrap();
        assert_eq!(default_nba_slate_date_iso(rollover), "2026-12-27");
        assert_eq!(
            default_nba_slate_date_pair_iso(rollover),
            ("2026-12-27".to_owned(), "2026-12-28".to_owned())
        );

        // Wall-clock cadence pacing subtracts elapsed scan time with 1s floor
        assert_eq!(compute_paced_sleep_secs(10, 4), 6);
        assert_eq!(compute_paced_sleep_secs(10, 10), 1);
        assert_eq!(compute_paced_sleep_secs(10, 25), 1);
        assert_eq!(compute_paced_sleep_secs(60, 0), 60);
    }
}
