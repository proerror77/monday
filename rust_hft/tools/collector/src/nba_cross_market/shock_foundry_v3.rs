//! Asynchronous non-blocking `MondayV3` Ontology projector for the Sub-Second NBA
//! Pre-Game Shock & Breaking-Injury RAPM Shadow Watcher (`SHADOW_ONLY_ZERO_REAL_MONEY`).
//!
//! Design invariants:
//! - Runs in an independent background Tokio task fed by a bounded `mpsc::channel` via
//!   non-blocking `try_send`, so Foundry HTTP latency NEVER stalls Polymarket WS ticks,
//!   Bluesky/X ingestion, or 1s markout sampling.
//! - Strictly enforces the live Ontology storage boundary: NEVER emits any of the 6
//!   simulated Shadow sources (`FORBIDDEN_LIVE_SHADOW_SOURCES`), ALWAYS sets
//!   `executable = false`, and omits `mandateRef` on every `Opportunity`.
//! - Dynamically re-reads `--token-file` on each push so automated operator token rotation
//!   continues seamlessly without restarting the watcher daemon.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{redirect, Client, Url};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::breaking_injury_stream::{
    BreakingInjuryEvent, InjuryRepricingDecision, ShadowSnipeVerdict,
};
use super::foundry_v3::{
    batch_requires_index_poll, bounded_candidate, StreamBatchSpec, SubmittedBatchReceipt,
    FORBIDDEN_LIVE_SHADOW_SOURCES, NBA_ADDRESSED_DIRECTIVES, ONTOLOGY_VERSION,
};
use super::spec::{polymarket_v2_taker_fee_per_share, sha256_jcs_value, EXECUTION_MODE};
use super::ws_shock_recorder::{CrossVenueShockSignal, MarkoutSampleRecord};

pub const SHOCK_FOUNDRY_STREAM_NAME: &str = "nba-subsecond-shock-rapm-v390";
pub const SHOCK_RAPM_MODEL_ID: &str = "monday.nba_cross_season_rapm.v1";

const SLOT_COUNT: usize = 8;

fn slot_key(index: usize) -> String {
    format!("src:opp:nba-shock:slot-{:02}", index + 1)
}

/// The single projector owns the ring. Never reuse a key at the same observation time.
#[derive(Default)]
pub(super) struct ShockSlots {
    event_checkpoints: bool,
    next: usize,
    reserved_at: [Option<i64>; SLOT_COUNT],
    parents: HashMap<String, Value>,
}

impl ShockSlots {
    fn reserve(&mut self, at: i64) -> Option<String> {
        let index = (0..SLOT_COUNT)
            .map(|n| (self.next + n) % SLOT_COUNT)
            .find(|&i| self.reserved_at[i].is_none_or(|last| last < at))?;
        self.next = (index + 1) % SLOT_COUNT;
        self.reserved_at[index] = Some(at);
        let key = slot_key(index);
        // Evict before submitting. A lost acknowledgement cannot revive the old occupant.
        self.parents.retain(|_, row| row["key"] != key);
        Some(key)
    }
}

/// Configuration for asynchronous Foundry `MondayV3` shock projection.
#[derive(Debug, Clone)]
pub struct ShockFoundryConfig {
    pub event_checkpoints: bool,
    pub foundry_url: String,
    pub token_file: PathBuf,
    pub organization: String,
    pub ontology: String,
    pub code_digest: String,
}

/// Telemetry counters exposed in `shock_watcher_status.json`.
#[derive(Debug, Default)]
pub struct ShockFoundryTelemetry {
    pub pushes_ok_total: AtomicU64,
    pub pushes_failed_total: AtomicU64,
    pub events_dropped_total: AtomicU64,
}

/// One independent tape record in a game observation.
#[derive(Debug, Clone)]
pub struct InjurySignal {
    pub event_id: String,
    pub record_sha256: String,
    pub event: BreakingInjuryEvent,
    pub decision: InjuryRepricingDecision,
}

/// Non-blocking events forwarded from the real-time shock loop to the background Foundry projector.
#[derive(Debug, Clone)]
pub enum ShockFoundryPushEvent {
    RegisterProgram {
        observed_utc_ms: i64,
        session_id: String,
        rapm_as_of_date: String,
        rapm_table_sha256: String,
        rapm_player_count: usize,
        tracked_underlyings: Vec<String>,
    },
    BreakingInjurySignals {
        signals: Vec<InjurySignal>,
        observed_utc_ms: i64,
        date_iso: String,
        poly_slug: String,
        away_team: String,
        home_team: String,
        rapm_table_sha256: String,
    },
    CrossVenueShock {
        record_sha256: String,
        observed_utc_ms: i64,
        date_iso: String,
        rapm_table_sha256: String,
        signal: Box<CrossVenueShockSignal>,
    },
    MarkoutUpdate {
        record_sha256: String,
        sample: Box<MarkoutSampleRecord>,
    },
}

/// Explicit relation target for `RelateV3DomainRecords` scoped to guaranteed-existing edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelateTargetSpec {
    pub domain: &'static str,
    pub object_type: &'static str,
    pub object_ids: Vec<String>,
    pub relation_names: &'static [&'static str],
}

/// Pure, unit-testable Foundry batch bundle ready to submit to `MondayV3`.
#[derive(Debug, Clone)]
pub struct BuiltShockFoundryBatch {
    pub observed_iso: String,
    pub batch_tag: String,
    pub batches: Vec<StreamBatchSpec>,
    pub relate_targets: Vec<RelateTargetSpec>,
    pub cached_opportunities: Vec<(String, Value)>,
}

fn format_utc_iso(utc_ms: i64) -> Result<String> {
    let dt = DateTime::<Utc>::from_timestamp_millis(utc_ms)
        .ok_or_else(|| anyhow::anyhow!("invalid UTC timestamp ms: {utc_ms}"))?;
    Ok(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn year_month_from_iso(iso: &str) -> &str {
    if iso.len() >= 7 {
        &iso[0..7]
    } else {
        "2026-12"
    }
}

fn dec_unsigned(v: f64) -> String {
    let clamped = if v.is_finite() { v.max(0.0) } else { 0.0 };
    format_trimmed_decimal(clamped, 6)
}

fn dec_signed(v: f64) -> String {
    let clean = if v.is_finite() { v } else { 0.0 };
    format_trimmed_decimal(clean, 6)
}

fn format_trimmed_decimal(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    if !s.contains('.') {
        return s;
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round4(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}

pub fn shock_program_id(observed_iso: &str) -> String {
    format!(
        "src:program:nba-pregame-shock-rapm-v1:{}",
        year_month_from_iso(observed_iso)
    )
}

/// Enforces the strict live `MondayV3` storage boundary fail-closed.
pub fn assert_shock_foundry_boundary(built: &BuiltShockFoundryBatch) -> Result<()> {
    for batch in &built.batches {
        if FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&batch.source) {
            bail!(
                "Live MondayV3 boundary violation: forbidden Shadow source '{}'",
                batch.source
            );
        }
        for row in &batch.rows {
            let props = &row["properties"];
            if batch.source == "OpportunitySource"
                && (!bounded_candidate(props)
                    || !(0..SLOT_COUNT).any(|i| row["key"] == slot_key(i)))
            {
                bail!("invalid shock opportunity or slot");
            }
            if batch.source == "OpportunityLegSource"
                && !built.cached_opportunities.iter().any(|(_, parent)| {
                    let Some(key) = parent["key"].as_str() else {
                        return false;
                    };
                    props["opportunityRef"] == key && row["key"] == format!("{key}:0")
                })
            {
                bail!("invalid shock leg or slot");
            }
        }
    }
    Ok(())
}

/// Validates a Foundry base URL (HTTPS or loopback HTTP only, no embedded credentials).
pub fn validate_shock_foundry_url(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw.trim()).with_context(|| format!("Invalid Foundry URL: {raw}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Foundry URL must not embed credentials; pass --token-file");
    }
    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Foundry URL missing host"))?;
    let is_loopback = host == "127.0.0.1" || host == "localhost" || host == "::1";
    if scheme != "https" && !(scheme == "http" && is_loopback) {
        bail!("Refusing non-HTTPS remote Foundry URL '{raw}'; use HTTPS or loopback HTTP");
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Builds `PlaybookProgramSource` registration batch for the sub-second NBA shock watcher.
pub struct ShockProgramBatchInput<'a> {
    pub observed_utc_ms: i64,
    pub session_id: &'a str,
    pub rapm_as_of_date: &'a str,
    pub rapm_table_sha256: &'a str,
    pub rapm_player_count: usize,
    pub tracked_underlyings: &'a [String],
    pub code_digest: &'a str,
}

pub fn build_shock_program_batch(
    input: &ShockProgramBatchInput<'_>,
) -> Result<BuiltShockFoundryBatch> {
    let ShockProgramBatchInput {
        observed_utc_ms,
        session_id,
        rapm_as_of_date,
        rapm_table_sha256,
        rapm_player_count,
        tracked_underlyings,
        code_digest,
    } = *input;
    let observed_iso = format_utc_iso(observed_utc_ms)?;
    let ym = year_month_from_iso(&observed_iso);
    let prog_id = shock_program_id(&observed_iso);

    let mut props = Map::new();
    props.insert(
        "title".to_owned(),
        json!(format!(
            "NBA Sub-Second Pre-Game Shock & Breaking-Injury Ridge RAPM Shadow Watcher ({ym})"
        )),
    );
    props.insert("archetype".to_owned(), json!("TargetExposure"));
    props.insert("paradigm".to_owned(), json!("prediction_parity"));
    if !tracked_underlyings.is_empty() {
        props.insert(
            "targetUnderlyingRefs".to_owned(),
            json!(tracked_underlyings),
        );
    }
    props.insert(
        "addressedDirectiveRefs".to_owned(),
        json!(NBA_ADDRESSED_DIRECTIVES),
    );
    props.insert(
        "objective".to_owned(),
        json!(format!(
            "Sub-second pre-game NBA breaking-injury (Bluesky Jetstream / optional X API v2) x Cross-Season Ridge RAPM ({rapm_player_count} players as_of={rapm_as_of_date}) & Kalshi-to-Polymarket WS L2 shock discovery with hard V2-fee overshoot ceilings and +5s..+180s markout capture ({EXECUTION_MODE}; session={session_id})"
        )),
    );
    props.insert(
        "executionRules".to_owned(),
        json!({
            "toxicityGuardMode": "pull_quotes",
            "legFailurePolicy": "ioc_unwind_immediately",
            "maxLegUnhedgedMs": 1000
        }),
    );
    props.insert(
        "applicableRegimes".to_owned(),
        json!(["normal", "pre_resolution_jump"]),
    );
    props.insert("codeDigest".to_owned(), json!(code_digest));
    props.insert("parameterDigest".to_owned(), json!(rapm_table_sha256));
    props.insert("knownAt".to_owned(), json!(observed_iso));

    let batch = StreamBatchSpec {
        source: "PlaybookProgramSource",
        rows: vec![json!({
            "key": prog_id,
            "properties": Value::Object(props),
        })],
    };

    let tag_digest = sha256_jcs_value(&json!({
        "session_id": session_id,
        "observed_iso": observed_iso,
        "rapm_table_sha256": rapm_table_sha256,
    }));

    let built = BuiltShockFoundryBatch {
        observed_iso,
        batch_tag: tag_digest[0..12].to_owned(),
        batches: vec![batch],
        relate_targets: vec![RelateTargetSpec {
            domain: "Strategy",
            object_type: "PlaybookProgram",
            object_ids: vec![prog_id],
            // Scope to addressedDirectives so tomorrow's not-yet-created Underlyings never 404.
            relation_names: &["addressedDirectives"],
        }],
        cached_opportunities: Vec::new(),
    };
    assert_shock_foundry_boundary(&built)?;
    Ok(built)
}

/// Inputs for projecting a live breaking-injury RAPM signal into `MondayV3`.
pub struct InjuryProjectionInput<'a> {
    pub event_id: &'a str,
    pub record_sha256: &'a str,
    pub observed_utc_ms: i64,
    pub date_iso: &'a str,
    pub poly_slug: &'a str,
    pub away_team: &'a str,
    pub home_team: &'a str,
    pub rapm_table_sha256: &'a str,
    pub event: &'a BreakingInjuryEvent,
    pub decision: &'a InjuryRepricingDecision,
}

/// Projects one live breaking-injury RAPM signal into `MondayV3` `Underlying`, `Opportunity`,
/// and `OpportunityLeg` batches (`executable = false`).
fn build_breaking_injury_foundry_batch(
    input: &InjuryProjectionInput<'_>,
    slots: &mut ShockSlots,
) -> Result<Option<BuiltShockFoundryBatch>> {
    if input.decision.verdict != ShadowSnipeVerdict::ActionableShadowSnipe
        || !input.decision.fillable_usd_under_ceiling.is_finite()
        || input.decision.fillable_usd_under_ceiling <= 0.0
    {
        return Ok(None);
    }
    let Some(entry_px) = input
        .decision
        .poly_best_ask
        .filter(|p| *p > 0.0 && *p < 1.0)
    else {
        return Ok(None);
    };
    let Some(opp_id) = slots.reserve(input.observed_utc_ms) else {
        return Ok(None);
    };
    let observed_iso = format_utc_iso(input.observed_utc_ms)?;
    let prog_id = shock_program_id(&observed_iso);
    let date_compact = input.date_iso.replace('-', "");
    let pair_key = format!("{}-{}", input.away_team, input.home_team);
    let underlying_id = format!("src:underlying:nba:{}:{pair_key}", input.date_iso);
    let beneficiary = &input.decision.beneficiary_team;
    let poly_mkt_id = format!("src:market:polymarket:{}:{beneficiary}", input.poly_slug);
    let leg_id = format!("{opp_id}:0");
    let fee_bps = input
        .decision
        .poly_v2_fee_at_ask
        .unwrap_or_else(|| polymarket_v2_taker_fee_per_share(entry_px, 0.05, 1.0));
    let fee_bps = round2(fee_bps * 10_000.0);
    let gross_edge_bps = round2((input.decision.theoretical_fair_prob - entry_px) * 10_000.0);
    let posterior_shift_bps = round2(
        (input.decision.theoretical_fair_prob - input.decision.anchor_prob_beneficiary) * 10_000.0,
    );
    let principal_usd = round2(input.decision.fillable_usd_under_ceiling.min(500.0));

    let causal_summary = format!(
        "{} ({}) {:?} via {} | rapm48={:+.2} out_logit={:.3} delta_w={:+.2} -> {} anchor={:.3} fair={:.3} ceiling={:.3} ask={:?} | {}",
        input.event.display_name,
        input.event.team_abbr,
        input.event.status,
        input.event.author_handle,
        input.event.rapm_per48,
        input.event.out_logit_shift,
        input.decision.delta_absence_weight,
        beneficiary,
        input.decision.anchor_prob_beneficiary,
        input.decision.theoretical_fair_prob,
        input.decision.max_buy_price_ceiling,
        entry_px,
        input.decision.reason,
    );
    let causal_summary_trunc: String = causal_summary.chars().take(950).collect();

    let mut batches = Vec::new();
    if slots.event_checkpoints {
        let domain_ctx = json!({
            "signalKind": "breaking_injury_rapm",
            "eventId": input.event_id,
            "playerNorm": input.event.player_norm,
            "displayName": input.event.display_name,
            "playerTeam": input.event.team_abbr,
            "beneficiaryTeam": beneficiary,
            "status": input.event.status,
            "sourceHandle": input.event.author_handle,
            "rapmPer48": input.event.rapm_per48,
            "outLogitShift": input.event.out_logit_shift,
            "deltaAbsenceWeight": input.decision.delta_absence_weight,
            "anchorProb": round4(input.decision.anchor_prob_beneficiary),
            "theoreticalFairProb": round4(input.decision.theoretical_fair_prob),
            "maxBuyCeiling": round4(input.decision.max_buy_price_ceiling),
            "polyBestAsk": entry_px,
            "kalshiMid": input.decision.kalshi_beneficiary_mid,
            "fillableUsdUnderCeiling": round2(input.decision.fillable_usd_under_ceiling),
            "verdict": input.decision.verdict,
        });

        let underlying_row = json!({
            "key": underlying_id,
            "properties": {
                "title": format!(
                    "NBA {} {} @ {} Official Game Winner",
                    input.date_iso, input.away_team, input.home_team
                ),
                "symbol": format!("NBA-{date_compact}-{pair_key}"),
                "kind": "world_event",
                "assetClass": "prediction_market",
                "eventOutcomeSpace": [input.away_team, input.home_team],
                "eventCheckpoint": {
                    "domainArchetype": "catalyst_actor",
                    "lifecycleStage": "pre_event",
                    "windowRegime": "quiescent_safe",
                    "checkpointCode": "PREGAME_BREAKING_INJURY_SHOCK",
                    "invalidationShock": false,
                    "shockSummary": format!(
                        "{} ({}) {:?} | {} fair={:.3} vs ask={:?}",
                        input.event.display_name,
                        input.event.team_abbr,
                        input.event.status,
                        beneficiary,
                        input.decision.theoretical_fair_prob,
                        entry_px
                    ).chars().take(480).collect::<String>(),
                    "domainContextJson": serde_json::to_string(&domain_ctx)?,
                    "observedAt": observed_iso,
                    "knownAt": observed_iso
                }
            }
        });

        batches.push(StreamBatchSpec {
            source: "UnderlyingSource",
            rows: vec![underlying_row],
        });
    }

    let opp_row = json!({
        "key": opp_id,
        "properties": {
            "title": format!(
                "NBA Shock {}@{} [{beneficiary}] {} {:?} fair={:.3} vs ask={:?} ({:?})",
                input.away_team,
                input.home_team,
                input.event.display_name,
                input.event.status,
                input.decision.theoretical_fair_prob,
                entry_px,
                input.decision.verdict,
            ),
            "programRef": prog_id,
            "paradigm": "prediction_parity",
            "opportunityFamily": "prediction_arb",
            "horizonKind": "sub_second",
            "atomicRequired": false,
            "isBenchmark": false,
            "detectedAt": observed_iso,
            "knownAt": observed_iso,
            "evidenceDigest": input.record_sha256,
            "sourceSystem": "monday:rust-nba-shock-watcher",
            "principal": {
                "assetId": "USDC",
                "amount": dec_signed(principal_usd)
            },
            "estimatedEdgeBps": gross_edge_bps,
            "estimatedCostBps": fee_bps,
            "costCoverage": "complete",
            "costBreakdown": {
                "totalCostBps": fee_bps, "coverage": "complete",
                "venueFeeBps": fee_bps, "slippageBps": 0.0
            },
            "forecastAssessment": {
                "domainArchetype": "catalyst_actor",
                "modelId": SHOCK_RAPM_MODEL_ID,
                "modelArtifactDigest": input.rapm_table_sha256,
                "marketAnchorProb": round4(input.decision.anchor_prob_beneficiary),
                "posteriorProb": round4(input.decision.theoretical_fair_prob),
                "posteriorShiftBps": posterior_shift_bps,
                "windowRegime": "quiescent_safe",
                "invalidationShockVeto": false,
                "recommendedExecutionTier": "taker_shock_snipe",
                "cancelBeforeLiveResume": true,
                "causalSummary": causal_summary_trunc,
                "assessedAt": observed_iso
            },
            "decayWindow": {
                "survivedMs": 0,
                "closeReason": "active"
            },
            "riskProfile": {
                "netDeltaUsd": principal_usd,
                "eventJumpMaxLossUsd": principal_usd
            },
            "riskState": "bounded",
            "rejectionReason": "none",
            "executable": false
        }
    });

    batches.push(StreamBatchSpec {
        source: "OpportunitySource",
        rows: vec![opp_row.clone()],
    });
    let mut relate_targets = vec![RelateTargetSpec {
        domain: "Opportunity",
        object_type: "Opportunity",
        object_ids: vec![opp_id.clone()],
        relation_names: &["program"],
    }];

    let leg_row = json!({
        "key": leg_id,
        "properties": {
            "title": format!("Leg 0 Polymarket Shock Taker {beneficiary}"),
            "opportunityRef": opp_id,
            "marketRef": poly_mkt_id,
            "legIndex": 0,
            "mechanic": "clob_order",
            "role": "hedge_taker",
            "side": "buy",
            "entryPrice": dec_unsigned(entry_px),
            "size": {
                "assetId": "USDC",
                "amount": dec_signed(principal_usd)
            },
            "verificationMethod": "depth_vwap",
            "entryAt": observed_iso
        }
    });
    batches.push(StreamBatchSpec {
        source: "OpportunityLegSource",
        rows: vec![leg_row],
    });
    relate_targets.push(RelateTargetSpec {
        domain: "Opportunity",
        object_type: "OpportunityLeg",
        object_ids: vec![leg_id],
        relation_names: &["opportunity"],
    });

    let built = BuiltShockFoundryBatch {
        observed_iso,
        batch_tag: input.record_sha256[0..12].to_owned(),
        batches,
        relate_targets,
        cached_opportunities: vec![(input.event_id.to_owned(), opp_row)],
    };
    assert_shock_foundry_boundary(&built)?;
    Ok(Some(built))
}

/// Preserve all tape references and vetoes in the optional game checkpoint.
/// Only actionable signals can occupy slots. Overflow stays on the local tape.
fn build_game_injuries<'a>(
    signals: impl IntoIterator<Item = InjuryProjectionInput<'a>>,
    slots: &mut ShockSlots,
) -> Result<Option<BuiltShockFoundryBatch>> {
    let inputs: Vec<_> = signals.into_iter().collect();
    let first = inputs.first().context("empty injury observation")?;
    let mut refs = Vec::new();
    let mut blocked = false;
    let mut seen = BTreeSet::new();
    for input in &inputs {
        if input.observed_utc_ms != first.observed_utc_ms
            || input.date_iso != first.date_iso
            || input.away_team != first.away_team
            || input.home_team != first.home_team
            || input.poly_slug != first.poly_slug
            || input.event.post_id != first.event.post_id
            || !seen.insert(input.event_id)
        {
            bail!("mixed game, observation or repeated injury event");
        }
        refs.push(json!({"eventId": input.event_id, "evidenceDigest": input.record_sha256}));
        blocked |= input.decision.verdict == ShadowSnipeVerdict::OvershootBlocked;
    }
    let mut result: Option<BuiltShockFoundryBatch> = None;
    for input in &inputs {
        let Some(next) = build_breaking_injury_foundry_batch(input, slots)? else {
            continue;
        };
        let Some(built) = result.as_mut() else {
            result = Some(next);
            continue;
        };
        for batch in next.batches {
            if batch.source == "UnderlyingSource" {
                continue;
            }
            if let Some(existing) = built.batches.iter_mut().find(|b| b.source == batch.source) {
                existing.rows.extend(batch.rows);
            } else {
                built.batches.push(batch);
            }
        }
        for target in next.relate_targets {
            if let Some(existing) = built
                .relate_targets
                .iter_mut()
                .find(|t| t.object_type == target.object_type)
            {
                existing.object_ids.extend(target.object_ids);
            } else {
                built.relate_targets.push(target);
            }
        }
        built.cached_opportunities.extend(next.cached_opportunities);
    }

    let Some(mut built) = result else {
        return Ok(None);
    };
    if refs.len() > 1 && slots.event_checkpoints {
        let context = json!({"signalKind":"breaking_injury_rapm", "events":refs});
        let digest = sha256_jcs_value(&context);
        let mut encoded = serde_json::to_string(&context)?;
        if encoded.chars().count() > 8_000 {
            // The tape retains the full set, including rejected and overflow events.
            encoded = serde_json::to_string(&json!({
                "signalKind": "breaking_injury_rapm", "eventCount": refs.len(),
                "eventSetDigest": digest,
                "firstEvidenceDigest": first.record_sha256,
                "lastEvidenceDigest": refs[refs.len() - 1]["evidenceDigest"],
            }))?;
        }
        built.batch_tag = digest[..12].to_owned();
        let checkpoint = &mut built.batches[0].rows[0]["properties"]["eventCheckpoint"];
        checkpoint["domainContextJson"] = json!(encoded);
        checkpoint["shockSummary"] = json!(format!(
            "{} simultaneous injury signals for {} @ {}",
            refs.len(),
            first.away_team,
            first.home_team
        ));
        checkpoint["invalidationShock"] = json!(blocked);
        if blocked {
            checkpoint["windowRegime"] = json!("frozen");
        }
    }
    assert_shock_foundry_boundary(&built)?;
    Ok(Some(built))
}

/// Projects one live cross-venue Kalshi 30s jump vs Polymarket WS L2 shock into `MondayV3`.
pub(super) fn build_cross_venue_shock_foundry_batch(
    record_sha256: &str,
    observed_utc_ms: i64,
    date_iso: &str,
    rapm_table_sha256: &str,
    signal: &CrossVenueShockSignal,
    slots: &mut ShockSlots,
) -> Result<Option<BuiltShockFoundryBatch>> {
    if signal.verdict != ShadowSnipeVerdict::ActionableShadowSnipe
        || !signal.fillable_usd_below_kalshi.is_finite()
        || signal.fillable_usd_below_kalshi <= 0.0
    {
        return Ok(None);
    }
    let Some(entry_px) = signal.poly_best_ask.filter(|p| *p > 0.0 && *p < 1.0) else {
        return Ok(None);
    };
    let Some(opp_id) = slots.reserve(observed_utc_ms) else {
        return Ok(None);
    };
    let observed_iso = format_utc_iso(observed_utc_ms)?;
    let prog_id = shock_program_id(&observed_iso);
    let date_compact = date_iso.replace('-', "");
    let pair_key = format!("{}-{}", signal.away_team, signal.home_team);
    let underlying_id = format!("src:underlying:nba:{date_iso}:{pair_key}");
    let rising = &signal.rising_team;
    let poly_mkt_id = format!("src:market:polymarket:{}:{rising}", signal.poly_slug);
    let leg_id = format!("{opp_id}:0");
    let fee_bps = signal
        .poly_v2_fee_at_ask
        .unwrap_or_else(|| polymarket_v2_taker_fee_per_share(entry_px, 0.05, 1.0));
    let fee_bps = round2(fee_bps * 10_000.0);
    let gross_edge_bps = round2((signal.kalshi_now_mid - entry_px) * 10_000.0);
    let principal_usd = round2(signal.fillable_usd_below_kalshi.min(500.0));

    let causal_summary = format!(
        "Kalshi {} 30s jump {:+.0}bps ({:.3}->{:.3}) vs Poly WS ask={:?} (age={:?}ms) fillable=${:.0} | {}",
        rising,
        signal.kalshi_delta_bps,
        signal.kalshi_prev_mid,
        signal.kalshi_now_mid,
        entry_px,
        signal.poly_ws_age_ms,
        signal.fillable_usd_below_kalshi,
        signal.reason
    );
    let causal_summary_trunc: String = causal_summary.chars().take(950).collect();

    let mut batches = Vec::new();
    if slots.event_checkpoints {
        let domain_ctx = json!({
            "signalKind": "cross_venue_kalshi_shock",
            "eventId": signal.event_id,
            "risingTeam": rising,
            "kalshiPrevMid": round4(signal.kalshi_prev_mid),
            "kalshiNowMid": round4(signal.kalshi_now_mid),
            "kalshiDeltaBps": round2(signal.kalshi_delta_bps),
            "polyBestAsk": entry_px,
            "polyWsAgeMs": signal.poly_ws_age_ms,
            "netLagEdgeBps": signal.net_lag_edge_bps.map(round2),
            "fillableUsdBelowKalshi": round2(signal.fillable_usd_below_kalshi),
            "verdict": signal.verdict,
        });

        let underlying_row = json!({
            "key": underlying_id,
            "properties": {
                "title": format!(
                    "NBA {date_iso} {} @ {} Official Game Winner",
                    signal.away_team, signal.home_team
                ),
                "symbol": format!("NBA-{date_compact}-{pair_key}"),
                "kind": "world_event",
                "assetClass": "prediction_market",
                "eventOutcomeSpace": [signal.away_team, signal.home_team],
                "eventCheckpoint": {
                    "domainArchetype": "pre_event_parity",
                    "lifecycleStage": "pre_event",
                    "windowRegime": "quiescent_safe",
                    "checkpointCode": "PREGAME_KALSHI_SHOCK_LAG",
                    "invalidationShock": false,
                    "shockSummary": format!(
                        "Kalshi {rising} {:+.0}bps ({:.3}->{:.3}) vs Poly ask={:?}",
                        signal.kalshi_delta_bps, signal.kalshi_prev_mid, signal.kalshi_now_mid, entry_px
                    ).chars().take(480).collect::<String>(),
                    "domainContextJson": serde_json::to_string(&domain_ctx)?,
                    "observedAt": observed_iso,
                    "knownAt": observed_iso
                }
            }
        });

        batches.push(StreamBatchSpec {
            source: "UnderlyingSource",
            rows: vec![underlying_row],
        });
    }

    let opp_row = json!({
        "key": opp_id,
        "properties": {
            "title": format!(
                "NBA Cross-Venue Shock {}@{} [{rising}] Kalshi {:+.0}bps vs Poly ask={:?} ({:?})",
                signal.away_team,
                signal.home_team,
                signal.kalshi_delta_bps,
                entry_px,
                signal.verdict,
            ),
            "programRef": prog_id,
            "paradigm": "prediction_parity",
            "opportunityFamily": "prediction_arb",
            "horizonKind": "sub_second",
            "atomicRequired": false,
            "isBenchmark": false,
            "detectedAt": observed_iso,
            "knownAt": observed_iso,
            "evidenceDigest": record_sha256,
            "sourceSystem": "monday:rust-nba-shock-watcher",
            "principal": {
                "assetId": "USDC",
                "amount": dec_signed(principal_usd)
            },
            "estimatedEdgeBps": gross_edge_bps,
            "estimatedCostBps": fee_bps,
            "costCoverage": "complete",
            "costBreakdown": {
                "totalCostBps": fee_bps, "coverage": "complete",
                "venueFeeBps": fee_bps, "slippageBps": 0.0
            },
            "forecastAssessment": {
                "domainArchetype": "pre_event_parity",
                "modelId": SHOCK_RAPM_MODEL_ID,
                "modelArtifactDigest": rapm_table_sha256,
                "marketAnchorProb": round4(signal.kalshi_prev_mid),
                "posteriorProb": round4(signal.kalshi_now_mid),
                "posteriorShiftBps": round2(signal.kalshi_delta_bps),
                "windowRegime": "quiescent_safe",
                "invalidationShockVeto": false,
                "recommendedExecutionTier": "taker_shock_snipe",
                "cancelBeforeLiveResume": true,
                "causalSummary": causal_summary_trunc,
                "assessedAt": observed_iso
            },
            "decayWindow": {
                "survivedMs": 0,
                "closeReason": "active"
            },
            "riskProfile": {
                "netDeltaUsd": principal_usd,
                "eventJumpMaxLossUsd": principal_usd
            },
            "riskState": "bounded",
            "rejectionReason": "none",
            "executable": false
        }
    });

    batches.push(StreamBatchSpec {
        source: "OpportunitySource",
        rows: vec![opp_row.clone()],
    });
    let mut relate_targets = vec![RelateTargetSpec {
        domain: "Opportunity",
        object_type: "Opportunity",
        object_ids: vec![opp_id.clone()],
        relation_names: &["program"],
    }];

    let leg_row = json!({
        "key": leg_id,
        "properties": {
            "title": format!("Leg 0 Polymarket Cross-Venue Lag Taker {rising}"),
            "opportunityRef": opp_id,
            "marketRef": poly_mkt_id,
            "legIndex": 0,
            "mechanic": "clob_order",
            "role": "hedge_taker",
            "side": "buy",
            "entryPrice": dec_unsigned(entry_px),
            "size": {
                "assetId": "USDC",
                "amount": dec_signed(principal_usd)
            },
            "verificationMethod": "depth_vwap",
            "entryAt": observed_iso
        }
    });
    batches.push(StreamBatchSpec {
        source: "OpportunityLegSource",
        rows: vec![leg_row],
    });
    relate_targets.push(RelateTargetSpec {
        domain: "Opportunity",
        object_type: "OpportunityLeg",
        object_ids: vec![leg_id],
        relation_names: &["opportunity"],
    });

    let built = BuiltShockFoundryBatch {
        observed_iso,
        batch_tag: record_sha256[0..12].to_owned(),
        batches,
        relate_targets,
        cached_opportunities: vec![(signal.event_id.clone(), opp_row)],
    };
    assert_shock_foundry_boundary(&built)?;
    Ok(Some(built))
}

/// Patches a cached parent `Opportunity` row's `decayWindow` with realized post-shock markout.
pub fn build_markout_decay_update_batch(
    cached_parent_row: &Value,
    record_sha256: &str,
    sample: &MarkoutSampleRecord,
) -> Result<BuiltShockFoundryBatch> {
    let observed_iso = format_utc_iso(sample.captured_utc_ms)?;
    let mut updated = cached_parent_row.clone();
    let survived_ms = (sample.horizon_secs.max(0)) * 1_000;
    let close_reason = if !sample.poly_quote_fresh && !sample.kalshi_quote_fresh {
        "observation_interrupted"
    } else if sample.horizon_secs >= 180 {
        "confirmed_closed"
    } else {
        "active"
    };
    // Only record fee-adjusted net Polymarket markout into peakNetBps; never mix un-fee-adjusted
    // Kalshi gross markout into peakNetBps when Polymarket quote is stale.
    let realized_bps = if sample.poly_quote_fresh {
        sample.net_markout_bps_vs_poly_mid.map(round2)
    } else {
        None
    };

    if let Some(props) = updated.get_mut("properties").and_then(Value::as_object_mut) {
        let prev_peak = props
            .get("decayWindow")
            .and_then(|dw| dw.get("peakNetBps"))
            .and_then(Value::as_f64);
        let peak_net_bps = match (prev_peak, realized_bps) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let mut dw = Map::new();
        dw.insert("survivedMs".to_owned(), json!(survived_ms));
        if let Some(pk) = peak_net_bps {
            dw.insert("peakNetBps".to_owned(), json!(pk));
        }
        dw.insert("closeReason".to_owned(), json!(close_reason));
        props.insert("decayWindow".to_owned(), Value::Object(dw));
        props.insert("knownAt".to_owned(), json!(observed_iso));
        props.insert("evidenceDigest".to_owned(), json!(record_sha256));
    }

    let opp_id = updated
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let built = BuiltShockFoundryBatch {
        observed_iso,
        batch_tag: record_sha256[0..12].to_owned(),
        batches: vec![StreamBatchSpec {
            source: "OpportunitySource",
            rows: vec![updated.clone()],
        }],
        relate_targets: vec![RelateTargetSpec {
            domain: "Opportunity",
            object_type: "Opportunity",
            object_ids: vec![opp_id],
            relation_names: &["program"],
        }],
        cached_opportunities: vec![(sample.parent_event_id.clone(), updated)],
    };
    assert_shock_foundry_boundary(&built)?;
    Ok(built)
}

async fn post_foundry_json(
    http: &Client,
    base_url: &str,
    bearer_token: &str,
    path: &str,
    body: &Value,
) -> Result<Value> {
    let url = format!("{base_url}{path}");
    let resp = http
        .post(&url)
        .bearer_auth(bearer_token)
        .json(body)
        .send()
        .await
        .with_context(|| format!("Foundry POST failed: {path}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Foundry POST {path} returned HTTP {status}: {}",
            text.chars().take(320).collect::<String>()
        );
    }
    serde_json::from_str::<Value>(&text)
        .with_context(|| format!("Invalid JSON response from Foundry {path}"))
}

// MondayV3 RelateV3DomainRecords accepts at most 32 IDs per request.
fn relation_chunks(
    targets: &[RelateTargetSpec],
) -> impl Iterator<Item = (&RelateTargetSpec, &[String])> {
    targets
        .iter()
        .flat_map(|target| target.object_ids.chunks(32).map(move |ids| (target, ids)))
}

async fn submit_built_shock_batch(
    http: &Client,
    base_url: &str,
    cfg: &ShockFoundryConfig,
    built: &BuiltShockFoundryBatch,
) -> Result<()> {
    assert_shock_foundry_boundary(built)?;
    let token = fs::read_to_string(&cfg.token_file)
        .with_context(|| format!("failed reading --token-file {}", cfg.token_file.display()))?;
    let token = token.trim();
    if token.is_empty() {
        bail!(
            "Foundry bearer token file {} is empty",
            cfg.token_file.display()
        );
    }

    let mut receipts = Vec::new();
    for batch in &built.batches {
        if batch.rows.is_empty() {
            continue;
        }
        let body = json!({
            "source": batch.source,
            "stream": SHOCK_FOUNDRY_STREAM_NAME,
            "observedAt": built.observed_iso,
            "batchId": format!("nba-shock-{}-{}", batch.source, sha256_jcs_value(&json!(batch.rows))),
            "mode": "stream",
            "rows": batch.rows,
            "deleted": [],
            "_organization": cfg.organization,
            "_ontology": cfg.ontology,
        });
        let resp = post_foundry_json(
            http,
            base_url,
            token,
            "/ontology/services/submit_stream_batch",
            &body,
        )
        .await
        .with_context(|| format!("submit_stream_batch source={}", batch.source))?;
        let tx_id = resp
            .get("transactionId")
            .or_else(|| resp.get("id"))
            .or_else(|| resp.pointer("/transaction/id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let initial_state = resp
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_owned();
        receipts.push(SubmittedBatchReceipt {
            source: batch.source.to_owned(),
            row_count: batch.rows.len(),
            tx_id,
            final_state: initial_state,
        });
    }

    for item in &mut receipts {
        if !batch_requires_index_poll(item)? {
            continue;
        }
        let mut state = item.final_state.clone();
        for _ in 0..120 {
            let poll_body = json!({
                "id": item.tx_id,
                "_organization": cfg.organization,
                "_ontology": cfg.ontology,
            });
            let st_resp = post_foundry_json(
                http,
                base_url,
                token,
                "/ontology/services/index_status",
                &poll_body,
            )
            .await?;
            if let Some(s) = st_resp
                .get("state")
                .or_else(|| st_resp.get("status"))
                .and_then(Value::as_str)
            {
                state = s.to_owned();
            }
            if state == "applied" || state == "failed" || state == "canceled" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if state != "applied" {
            bail!(
                "Foundry shock batch {} ({}) ended in state={state}",
                item.source,
                item.tx_id
            );
        }
        item.final_state = state;
    }

    for (target, object_ids) in relation_chunks(&built.relate_targets) {
        let mut input_map = Map::new();
        input_map.insert("domain".to_owned(), json!(target.domain));
        input_map.insert("objectTypes".to_owned(), json!([target.object_type]));
        input_map.insert("objectIds".to_owned(), json!(object_ids));
        if !target.relation_names.is_empty() {
            input_map.insert("relationNames".to_owned(), json!(target.relation_names));
        }
        let req_body = json!({
            "action": "RelateV3DomainRecords",
            "input": Value::Object(input_map),
            "requestId": format!(
                "nba-shock-rel-{}-{}-{}",
                target.object_type,
                built.batch_tag,
                &Uuid::new_v4().to_string()[0..8]
            ),
            "organization": cfg.organization,
            "ontology": cfg.ontology,
        });
        post_foundry_json(http, base_url, token, "/ontology/actions", &req_body)
            .await
            .with_context(|| {
                format!(
                    "RelateV3DomainRecords failed for {}/{}",
                    target.domain, target.object_type
                )
            })?;
    }

    Ok(())
}

/// Spawns the asynchronous off-loop Foundry `MondayV3` shock projector task.
pub fn spawn_shock_foundry_pusher_task(
    cfg: ShockFoundryConfig,
    mut rx: mpsc::Receiver<ShockFoundryPushEvent>,
    telemetry: Arc<ShockFoundryTelemetry>,
) -> Result<JoinHandle<()>> {
    let base_url = validate_shock_foundry_url(&cfg.foundry_url)?;
    let http = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent(format!(
            "monday-hft-collector/0.2.0 (readonly-nba-shock-foundry MondayV3/{ONTOLOGY_VERSION})"
        ))
        .build()
        .context("failed building Foundry shock HTTP client")?;

    Ok(tokio::spawn(async move {
        let mut slots = ShockSlots {
            event_checkpoints: cfg.event_checkpoints,
            ..Default::default()
        };
        let mut registered_program_ym: Option<String> = None;
        let mut last_program_meta: Option<(String, String, String, usize, Vec<String>)> = None;

        while let Some(ev) = rx.recv().await {
            let mut rollover_obs_ms: Option<i64> = None;
            let mut explicit_program_ym: Option<String> = None;
            let built_res: Result<Option<BuiltShockFoundryBatch>> = match ev {
                ShockFoundryPushEvent::RegisterProgram {
                    observed_utc_ms,
                    session_id,
                    rapm_as_of_date,
                    rapm_table_sha256,
                    rapm_player_count,
                    tracked_underlyings,
                } => {
                    last_program_meta = Some((
                        session_id.clone(),
                        rapm_as_of_date.clone(),
                        rapm_table_sha256.clone(),
                        rapm_player_count,
                        tracked_underlyings.clone(),
                    ));
                    explicit_program_ym = format_utc_iso(observed_utc_ms)
                        .ok()
                        .map(|iso| year_month_from_iso(&iso).to_owned());
                    build_shock_program_batch(&ShockProgramBatchInput {
                        observed_utc_ms,
                        session_id: &session_id,
                        rapm_as_of_date: &rapm_as_of_date,
                        rapm_table_sha256: &rapm_table_sha256,
                        rapm_player_count,
                        tracked_underlyings: &tracked_underlyings,
                        code_digest: &cfg.code_digest,
                    })
                    .map(Some)
                }
                ShockFoundryPushEvent::BreakingInjurySignals {
                    signals,
                    observed_utc_ms,
                    date_iso,
                    poly_slug,
                    away_team,
                    home_team,
                    rapm_table_sha256,
                } => {
                    rollover_obs_ms = Some(observed_utc_ms);
                    build_game_injuries(
                        signals.iter().map(|signal| InjuryProjectionInput {
                            event_id: &signal.event_id,
                            record_sha256: &signal.record_sha256,
                            observed_utc_ms,
                            date_iso: &date_iso,
                            poly_slug: &poly_slug,
                            away_team: &away_team,
                            home_team: &home_team,
                            rapm_table_sha256: &rapm_table_sha256,
                            event: &signal.event,
                            decision: &signal.decision,
                        }),
                        &mut slots,
                    )
                }
                ShockFoundryPushEvent::CrossVenueShock {
                    record_sha256,
                    observed_utc_ms,
                    date_iso,
                    rapm_table_sha256,
                    signal,
                } => {
                    rollover_obs_ms = Some(observed_utc_ms);
                    build_cross_venue_shock_foundry_batch(
                        &record_sha256,
                        observed_utc_ms,
                        &date_iso,
                        &rapm_table_sha256,
                        &signal,
                        &mut slots,
                    )
                }
                ShockFoundryPushEvent::MarkoutUpdate {
                    record_sha256,
                    sample,
                } => {
                    // Always accumulate realized net peak across all horizons (+5/+15/+30/+60/+180s)
                    // in memory, while throttling Foundry HTTP submissions to +30s and +180s.
                    if let Some(parent_row) = slots.parents.get(&sample.parent_event_id).cloned() {
                        match build_markout_decay_update_batch(&parent_row, &record_sha256, &sample)
                        {
                            Ok(built) => {
                                for (ev_id, opp_row) in &built.cached_opportunities {
                                    slots.parents.insert(ev_id.clone(), opp_row.clone());
                                }
                                if sample.horizon_secs == 30 || sample.horizon_secs >= 180 {
                                    Ok(Some(built))
                                } else {
                                    Ok(None)
                                }
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        Ok(None)
                    }
                }
            };

            let built = match built_res {
                Ok(Some(built)) => built,
                Ok(None) => continue,
                Err(err) => {
                    telemetry
                        .pushes_failed_total
                        .fetch_add(1, Ordering::Relaxed);
                    eprintln!("[FOUNDRY-WARN] Failed building Foundry shock projection: {err:#}");
                    tracing::warn!(error = %err, "Failed building Foundry shock projection");
                    continue;
                }
            };
            // If UTC month rolled over (or initial RegisterProgram failed previously), ensure
            // target month's PlaybookProgramSource exists before submitting Opportunity rows.
            if let (Some(obs_ms), Some((sid, as_of, rapm_sha, p_cnt, underlyings))) =
                (rollover_obs_ms, last_program_meta.as_ref())
            {
                if let Ok(iso) = format_utc_iso(obs_ms) {
                    let target_ym = year_month_from_iso(&iso).to_owned();
                    if registered_program_ym.as_deref() != Some(target_ym.as_str()) {
                        match build_shock_program_batch(&ShockProgramBatchInput {
                            observed_utc_ms: obs_ms,
                            session_id: sid,
                            rapm_as_of_date: as_of,
                            rapm_table_sha256: rapm_sha,
                            rapm_player_count: *p_cnt,
                            tracked_underlyings: underlyings,
                            code_digest: &cfg.code_digest,
                        }) {
                            Ok(prog_batch) => {
                                match submit_built_shock_batch(&http, &base_url, &cfg, &prog_batch)
                                    .await
                                {
                                    Ok(()) => {
                                        registered_program_ym = Some(target_ym);
                                        telemetry.pushes_ok_total.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(err) => {
                                        telemetry
                                            .pushes_failed_total
                                            .fetch_add(1, Ordering::Relaxed);
                                        eprintln!(
                                            "[FOUNDRY-WARN] Failed registering rolled-over month PlaybookProgramSource: {err:#}"
                                        );
                                        tracing::warn!(error = %err, "Failed registering rolled-over month PlaybookProgramSource");
                                        continue;
                                    }
                                }
                            }
                            Err(err) => {
                                telemetry
                                    .pushes_failed_total
                                    .fetch_add(1, Ordering::Relaxed);
                                eprintln!(
                                    "[FOUNDRY-WARN] Failed building rolled-over month PlaybookProgramSource: {err:#}"
                                );
                                tracing::warn!(error = %err, "Failed building rolled-over month PlaybookProgramSource");
                                continue;
                            }
                        }
                    }
                }
            }

            match submit_built_shock_batch(&http, &base_url, &cfg, &built).await {
                Ok(()) => {
                    slots.parents.extend(built.cached_opportunities);
                    if let Some(ym) = explicit_program_ym {
                        registered_program_ym = Some(ym);
                    }
                    telemetry.pushes_ok_total.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) => {
                    telemetry
                        .pushes_failed_total
                        .fetch_add(1, Ordering::Relaxed);
                    eprintln!("[FOUNDRY-WARN] Async Foundry shock push failed: {err:#}");
                    tracing::warn!(error = %err, "Async Foundry shock push failed");
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests;
