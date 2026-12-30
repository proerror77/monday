//! Pure-Rust Polymarket NBA Live L2 Orderbook Tape Recorder & In-Play Dead-Ball Shadow
//! State Machine (`SHADOW_ONLY_ZERO_REAL_MONEY`).
//!
//! Records full top-N Polymarket Protocol V2 L2 order books alongside Kalshi anchors and
//! ESPN live clock/score state into an RFC-8785 JCS SHA-256 hash-chained `l2_tape.jsonl`,
//! and drives a deterministic read-only Shadow state machine (`inplay_shadow_state.json`)
//! for pre-game passive zero-fee dip-buy limit quotes and dead-ball intermission monitoring.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use hft_fs_safety::{ensure_real_directory, write_json_atomic, WritePolicy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::ledger::RawFileSha256;
use super::market_data::{
    BookLevel, EspnGameAnchor, EspnLiveGameStatus, KalshiNbaGame, OutcomeOrderBook,
    PolymarketNbaGame,
};
use super::spec::{sha256_jcs_value, EXECUTION_MODE};

pub const L2_TAPE_SCHEMA_VERSION: &str = "monday.nba_l2_inplay_tape.v1";
pub const DEFAULT_L2_TAPE_DEPTH: usize = 20;

/// Deterministic in-play Shadow state machine phase for one NBA game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InPlayShadowPhase {
    PreGameObserving,
    TipoffFreezeCancel,
    InPlayLiveActive,
    InPlayDeadBallIntermission,
    PostGameSettled,
    FailClosedBlocked,
}

impl InPlayShadowPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreGameObserving => "pre_game_observing",
            Self::TipoffFreezeCancel => "tipoff_freeze_cancel",
            Self::InPlayLiveActive => "in_play_live_active",
            Self::InPlayDeadBallIntermission => "in_play_dead_ball_intermission",
            Self::PostGameSettled => "post_game_settled",
            Self::FailClosedBlocked => "fail_closed_blocked",
        }
    }
}

/// Checks whether an ESPN live game status explicitly represents a scheduled dead-ball
/// intermission (end of Q1, halftime, or end of Q3) with zero clock remaining.
pub fn is_verified_scheduled_intermission(live: &EspnLiveGameStatus) -> bool {
    let name_up = live.status_name.trim().to_ascii_uppercase();
    let detail_low = live.status_detail.trim().to_ascii_lowercase();
    let period_ok = matches!(live.period, Some(1..=3));
    if name_up == "STATUS_HALFTIME" || detail_low == "halftime" {
        return true;
    }
    if name_up == "STATUS_END_PERIOD" && period_ok {
        return true;
    }
    let clock_zero = live.clock_secs.is_some_and(|c| c <= 0.05)
        || live
            .display_clock
            .as_deref()
            .is_some_and(|d| matches!(d.trim(), "0.0" | "0:00" | "00:00"));
    period_ok
        && clock_zero
        && (detail_low.contains("end of 1st")
            || detail_low.contains("end of 2nd")
            || detail_low.contains("end of 3rd")
            || detail_low.contains("halftime"))
}

/// Fail-closed classifier mapping live Polymarket + ESPN state into `InPlayShadowPhase`.
pub fn classify_inplay_shadow_phase(
    poly: &PolymarketNbaGame,
    espn: Option<&EspnGameAnchor>,
    now_utc_ms: i64,
    tipoff_freeze_seconds: i64,
) -> InPlayShadowPhase {
    if poly.poly_venue_settled {
        return InPlayShadowPhase::PostGameSettled;
    }
    if !poly.away_book.has_valid_two_sided_book()
        || !poly.home_book.has_valid_two_sided_book()
        || !poly.poly_accepting_orders
    {
        return InPlayShadowPhase::FailClosedBlocked;
    }

    let Some(anchor) = espn else {
        return InPlayShadowPhase::FailClosedBlocked;
    };
    let state_low = anchor.state.trim().to_ascii_lowercase();
    match state_low.as_str() {
        "post" => InPlayShadowPhase::PostGameSettled,
        "in" => {
            if anchor
                .live_status
                .as_ref()
                .is_some_and(is_verified_scheduled_intermission)
            {
                InPlayShadowPhase::InPlayDeadBallIntermission
            } else {
                InPlayShadowPhase::InPlayLiveActive
            }
        }
        "pre" => {
            let tipoff_ms = anchor.tipoff_utc_ms.or(poly.start_time_utc_ms);
            let Some(tip) = tipoff_ms else {
                return InPlayShadowPhase::FailClosedBlocked;
            };
            let secs_to_tip = (tip - now_utc_ms) / 1_000;
            if secs_to_tip <= 0 {
                InPlayShadowPhase::InPlayLiveActive
            } else if secs_to_tip <= tipoff_freeze_seconds {
                InPlayShadowPhase::TipoffFreezeCancel
            } else {
                InPlayShadowPhase::PreGameObserving
            }
        }
        _ => InPlayShadowPhase::FailClosedBlocked,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeL2DepthSnapshot {
    pub token_id: String,
    pub best_bid: Option<f64>,
    pub best_ask: Option<f64>,
    pub mid_price: Option<f64>,
    pub spread_bps: Option<f64>,
    pub crossed: bool,
    pub top3_bid_usd: f64,
    pub top3_ask_usd: f64,
    pub total_bid_usd: f64,
    pub total_ask_usd: f64,
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
}

impl OutcomeL2DepthSnapshot {
    pub fn from_book(book: &OutcomeOrderBook, max_levels: usize) -> Self {
        let best_bid = book.best_bid();
        let best_ask = book.best_ask();
        let crossed = matches!((best_bid, best_ask), (Some(b), Some(a)) if b >= a);
        let mid_price = book.mid_price();
        let spread_bps = match (best_bid, best_ask) {
            (Some(b), Some(a)) if a > b => Some(((a - b) * 10_000.0 * 100.0).round() / 100.0),
            _ => None,
        };
        let total_bid_usd: f64 = book.bids.iter().map(|l| l.price * l.size_shares).sum();
        let total_ask_usd = book.total_ask_usd();
        Self {
            token_id: book.token_id.clone(),
            best_bid,
            best_ask,
            mid_price,
            spread_bps,
            crossed,
            top3_bid_usd: round2(book.top_n_bid_usd(3)),
            top3_ask_usd: round2(book.top_n_ask_usd(3)),
            total_bid_usd: round2(total_bid_usd),
            total_ask_usd: round2(total_ask_usd),
            bids: book.bids.iter().take(max_levels).cloned().collect(),
            asks: book.asks.iter().take(max_levels).cloned().collect(),
        }
    }

    /// Returns true only when both best bid and best ask exist with `0 < bid < ask < 1`.
    pub fn has_valid_two_sided_book(&self) -> bool {
        !self.crossed
            && matches!(
                (self.best_bid, self.best_ask),
                (Some(b), Some(a)) if b > 0.0 && a < 1.0 && a > b
            )
    }

    /// Returns visible USD notional offered on the ask side strictly at or below `max_ask_price`.
    pub fn ask_usd_at_or_below(&self, max_ask_price: f64) -> f64 {
        if self.crossed || !max_ask_price.is_finite() {
            return 0.0;
        }
        self.asks
            .iter()
            .filter(|lvl| lvl.price <= max_ask_price + 1e-9)
            .map(|lvl| lvl.price * lvl.size_shares)
            .sum()
    }

    /// Returns visible share count offered on the ask side strictly at or below `max_ask_price`.
    pub fn ask_shares_at_or_below(&self, max_ask_price: f64) -> f64 {
        if self.crossed || !max_ask_price.is_finite() {
            return 0.0;
        }
        self.asks
            .iter()
            .filter(|lvl| lvl.price <= max_ask_price + 1e-9)
            .map(|lvl| lvl.size_shares)
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NbaL2GameTapeRecord {
    pub date_iso: String,
    pub poly_slug: String,
    pub kalshi_event_ticker: Option<String>,
    pub away_team: String,
    pub home_team: String,
    pub phase: InPlayShadowPhase,
    pub espn_state: Option<String>,
    pub live_status: Option<EspnLiveGameStatus>,
    pub kalshi_away_mid: Option<f64>,
    pub kalshi_home_mid: Option<f64>,
    pub away_l2: OutcomeL2DepthSnapshot,
    pub home_l2: OutcomeL2DepthSnapshot,
}

impl NbaL2GameTapeRecord {
    pub fn build(
        poly: &PolymarketNbaGame,
        kalshi: Option<&KalshiNbaGame>,
        espn: Option<&EspnGameAnchor>,
        now_utc_ms: i64,
        tipoff_freeze_seconds: i64,
        max_levels: usize,
    ) -> Self {
        let phase = classify_inplay_shadow_phase(poly, espn, now_utc_ms, tipoff_freeze_seconds);
        Self {
            date_iso: poly.date_iso.clone(),
            poly_slug: poly.slug.clone(),
            kalshi_event_ticker: kalshi.map(|k| k.event_ticker.clone()),
            away_team: poly.away_team.clone(),
            home_team: poly.home_team.clone(),
            phase,
            espn_state: espn.map(|e| e.state.clone()),
            live_status: espn.and_then(|e| e.live_status.clone()),
            kalshi_away_mid: kalshi.and_then(|k| k.away_mid),
            kalshi_home_mid: kalshi.and_then(|k| k.home_mid),
            away_l2: OutcomeL2DepthSnapshot::from_book(&poly.away_book, max_levels),
            home_l2: OutcomeL2DepthSnapshot::from_book(&poly.home_book, max_levels),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NbaL2TapeFrame {
    pub schema_version: String,
    pub execution_mode: String,
    pub date_iso: String,
    pub captured_utc_ms: i64,
    pub prev_frame_sha256: String,
    pub frame_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquisition_error: Option<String>,
    pub games: Vec<NbaL2GameTapeRecord>,
}

/// Shadow passive zero-fee limit bid resting for a predicted favorite during trailing dips.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowDipLimitQuote {
    pub quote_key: String,
    pub poly_slug: String,
    pub team: String,
    pub token_id: String,
    pub limit_bid_price: f64,
    pub notional_usd: f64,
    pub allow_inplay_dip_fill: bool,
    pub armed_utc_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowInPlayFill {
    pub quote_key: String,
    pub poly_slug: String,
    pub team: String,
    pub token_id: String,
    pub fill_price: f64,
    pub fee_per_share: f64,
    pub notional_usd: f64,
    pub visible_ask_depth_usd: f64,
    pub phase_at_fill: InPlayShadowPhase,
    pub filled_utc_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseTransitionEvent {
    pub poly_slug: String,
    pub from_phase: Option<InPlayShadowPhase>,
    pub to_phase: InPlayShadowPhase,
    pub observed_utc_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowCancelEvent {
    pub quote_key: String,
    pub reason: String,
    pub canceled_utc_ms: i64,
}

pub const ONTOLOGY_QUOTE_JOURNAL_SCHEMA_VERSION: &str =
    "monday.nba_l2_ontology_quote_journal_entry.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OntologyQuoteJournalOp {
    RevokeUnapproved,
    ReconcileAndArm,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OntologyQuoteJournalEntry {
    pub schema_version: String,
    pub execution_mode: String,
    pub entry_seq: usize,
    pub after_frame_sha256: String,
    pub recorded_utc_ms: i64,
    pub op: OntologyQuoteJournalOp,
    pub decisions: Vec<super::inplay_ontology::OntologyAdjudicatedInPlayDecision>,
    pub prev_entry_sha256: String,
    pub entry_sha256: String,
}

/// Deterministic read-only In-Play Shadow State Machine (`SHADOW_ONLY_ZERO_REAL_MONEY`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InPlayShadowStateMachine {
    pub last_frame_sha256: String,
    pub frame_count: usize,
    #[serde(default)]
    pub applied_ontology_journal_seq: usize,
    #[serde(default)]
    pub last_ontology_journal_sha256: String,
    pub game_phases: BTreeMap<String, InPlayShadowPhase>,
    pub resting_dip_quotes: BTreeMap<String, ShadowDipLimitQuote>,
    /// Quote keys armed strictly for a quiescent dead-ball intermission that MUST auto-cancel
    /// the instant `InPlayLiveActive` resumes (`ForecastAssessmentSpec.cancelBeforeLiveResume`).
    #[serde(default)]
    pub deadball_only_quote_keys: BTreeSet<String>,
    pub shadow_fills: Vec<ShadowInPlayFill>,
    pub cancel_events: Vec<ShadowCancelEvent>,
    pub recent_transitions: Vec<PhaseTransitionEvent>,
}

const MAX_RECENT_TRANSITIONS: usize = 256;

impl InPlayShadowStateMachine {
    /// Arms a passive zero-fee Shadow dip-buy limit quote (strictly Shadow; no real order).
    pub fn arm_dip_quote(&mut self, quote: ShadowDipLimitQuote) -> Result<()> {
        if !quote.limit_bid_price.is_finite()
            || quote.limit_bid_price <= 0.01
            || quote.limit_bid_price >= 0.99
        {
            bail!("Invalid ShadowDipLimitQuote limit_bid_price");
        }
        if !quote.notional_usd.is_finite() || quote.notional_usd <= 0.0 {
            bail!("Invalid ShadowDipLimitQuote notional_usd");
        }
        self.resting_dip_quotes
            .insert(quote.quote_key.clone(), quote);
        Ok(())
    }

    /// Arms an Ontology-adjudicated dead-ball intermission quote, recording whether it must be
    /// automatically canceled before live running-clock play resumes.
    pub fn arm_deadball_intermission_quote(
        &mut self,
        quote: ShadowDipLimitQuote,
        cancel_before_live_resume: bool,
    ) -> Result<()> {
        let qk = quote.quote_key.clone();
        self.arm_dip_quote(quote)?;
        if cancel_before_live_resume {
            self.deadball_only_quote_keys.insert(qk);
        } else {
            self.deadball_only_quote_keys.remove(&qk);
        }
        Ok(())
    }

    /// Reconciles one verified `NbaL2TapeFrame` into phase transitions, strict L2 trade-through
    /// Shadow fills (zero maker fee), and fail-closed cancellations.
    pub fn reconcile_frame(&mut self, frame: &NbaL2TapeFrame) {
        if let Some(err_reason) = &frame.acquisition_error {
            self.cancel_all_on_error(
                &format!("acquisition_failure:{err_reason}"),
                frame.captured_utc_ms,
            );
            self.last_frame_sha256 = frame.frame_sha256.clone();
            self.frame_count += 1;
            return;
        }
        let mut seen_slugs = std::collections::BTreeSet::new();
        let mut consumed_ask_shares_by_outcome: BTreeMap<(String, String), f64> = BTreeMap::new();

        for g in &frame.games {
            seen_slugs.insert(g.poly_slug.clone());
            let prev = self.game_phases.insert(g.poly_slug.clone(), g.phase);
            if prev != Some(g.phase) {
                self.recent_transitions.push(PhaseTransitionEvent {
                    poly_slug: g.poly_slug.clone(),
                    from_phase: prev,
                    to_phase: g.phase,
                    observed_utc_ms: frame.captured_utc_ms,
                });
                if self.recent_transitions.len() > MAX_RECENT_TRANSITIONS {
                    let excess = self.recent_transitions.len() - MAX_RECENT_TRANSITIONS;
                    self.recent_transitions.drain(0..excess);
                }
            }

            // Deterministic price-time priority ordering within each game
            let mut matching_quotes: Vec<&ShadowDipLimitQuote> = self
                .resting_dip_quotes
                .values()
                .filter(|q| q.poly_slug == g.poly_slug)
                .collect();
            matching_quotes.sort_by(|a, b| {
                b.limit_bid_price
                    .total_cmp(&a.limit_bid_price)
                    .then_with(|| a.armed_utc_ms.cmp(&b.armed_utc_ms))
                    .then_with(|| a.quote_key.cmp(&b.quote_key))
            });
            let matching_keys: Vec<String> = matching_quotes
                .into_iter()
                .map(|q| q.quote_key.clone())
                .collect();

            for qk in matching_keys {
                let Some(q) = self.resting_dip_quotes.get(&qk).cloned() else {
                    continue;
                };
                match g.phase {
                    InPlayShadowPhase::PostGameSettled | InPlayShadowPhase::FailClosedBlocked => {
                        self.resting_dip_quotes.remove(&qk);
                        self.deadball_only_quote_keys.remove(&qk);
                        self.cancel_events.push(ShadowCancelEvent {
                            quote_key: qk,
                            reason: format!("phase_{}", g.phase.as_str()),
                            canceled_utc_ms: frame.captured_utc_ms,
                        });
                    }
                    InPlayShadowPhase::TipoffFreezeCancel if !q.allow_inplay_dip_fill => {
                        self.resting_dip_quotes.remove(&qk);
                        self.deadball_only_quote_keys.remove(&qk);
                        self.cancel_events.push(ShadowCancelEvent {
                            quote_key: qk,
                            reason: "tipoff_freeze_cancel".to_owned(),
                            canceled_utc_ms: frame.captured_utc_ms,
                        });
                    }
                    InPlayShadowPhase::InPlayLiveActive
                        if self.deadball_only_quote_keys.contains(&qk) =>
                    {
                        self.resting_dip_quotes.remove(&qk);
                        self.deadball_only_quote_keys.remove(&qk);
                        self.cancel_events.push(ShadowCancelEvent {
                            quote_key: qk,
                            reason: "cancel_before_live_resume".to_owned(),
                            canceled_utc_ms: frame.captured_utc_ms,
                        });
                    }
                    InPlayShadowPhase::InPlayLiveActive
                    | InPlayShadowPhase::InPlayDeadBallIntermission
                        if !q.allow_inplay_dip_fill =>
                    {
                        self.resting_dip_quotes.remove(&qk);
                        self.deadball_only_quote_keys.remove(&qk);
                        self.cancel_events.push(ShadowCancelEvent {
                            quote_key: qk,
                            reason: format!("inplay_not_authorized:{}", g.phase.as_str()),
                            canceled_utc_ms: frame.captured_utc_ms,
                        });
                    }
                    InPlayShadowPhase::PreGameObserving
                    | InPlayShadowPhase::TipoffFreezeCancel
                    | InPlayShadowPhase::InPlayLiveActive
                    | InPlayShadowPhase::InPlayDeadBallIntermission => {
                        let book = if q.team == g.away_team {
                            &g.away_l2
                        } else if q.team == g.home_team {
                            &g.home_l2
                        } else {
                            continue;
                        };
                        // Require a valid two-sided book before any Shadow fill; cancel fail-closed if one-sided/crossed.
                        if !book.has_valid_two_sided_book() {
                            self.resting_dip_quotes.remove(&qk);
                            self.cancel_events.push(ShadowCancelEvent {
                                quote_key: qk,
                                reason: "missing_two_sided_book".to_owned(),
                                canceled_utc_ms: frame.captured_utc_ms,
                            });
                            continue;
                        }
                        // Strict L2 1-cent trade-through fill: best ask <= limit - 0.01 AND
                        // remaining unconsumed visible ask depth at/below limit - 0.01 covers required shares.
                        let trade_through_px = q.limit_bid_price - 0.01;
                        if trade_through_px > 0.0
                            && book
                                .best_ask
                                .is_some_and(|ask| ask <= trade_through_px + 1e-9)
                        {
                            let outcome_key = (g.poly_slug.clone(), q.team.clone());
                            let required_shares = q.notional_usd / q.limit_bid_price;
                            let already_used_shares = consumed_ask_shares_by_outcome
                                .get(&outcome_key)
                                .copied()
                                .unwrap_or(0.0);
                            let remaining_shares = (book.ask_shares_at_or_below(trade_through_px)
                                - already_used_shares)
                                .max(0.0);
                            if remaining_shares + 1e-6 >= required_shares {
                                consumed_ask_shares_by_outcome
                                    .insert(outcome_key, already_used_shares + required_shares);
                                let avail_usd = book.ask_usd_at_or_below(trade_through_px);
                                self.resting_dip_quotes.remove(&qk);
                                self.deadball_only_quote_keys.remove(&qk);
                                self.shadow_fills.push(ShadowInPlayFill {
                                    quote_key: q.quote_key,
                                    poly_slug: q.poly_slug,
                                    team: q.team,
                                    token_id: q.token_id,
                                    fill_price: q.limit_bid_price,
                                    fee_per_share: 0.0,
                                    notional_usd: q.notional_usd,
                                    visible_ask_depth_usd: round2(avail_usd),
                                    phase_at_fill: g.phase,
                                    filled_utc_ms: frame.captured_utc_ms,
                                });
                            }
                        }
                    }
                }
            }
        }

        // Cancel quotes for games that vanished from the live feed (fail-closed)
        let vanished: Vec<String> = self
            .resting_dip_quotes
            .values()
            .filter(|q| !seen_slugs.contains(&q.poly_slug))
            .map(|q| q.quote_key.clone())
            .collect();
        for qk in vanished {
            self.resting_dip_quotes.remove(&qk);
            self.cancel_events.push(ShadowCancelEvent {
                quote_key: qk,
                reason: "vanished_from_feed".to_owned(),
                canceled_utc_ms: frame.captured_utc_ms,
            });
        }

        self.last_frame_sha256 = frame.frame_sha256.clone();
        self.frame_count += 1;
    }

    pub fn cancel_all_on_error(&mut self, reason: &str, now_utc_ms: i64) {
        let keys: Vec<String> = self.resting_dip_quotes.keys().cloned().collect();
        for qk in keys {
            self.resting_dip_quotes.remove(&qk);
            self.deadball_only_quote_keys.remove(&qk);
            self.cancel_events.push(ShadowCancelEvent {
                quote_key: qk,
                reason: reason.to_owned(),
                canceled_utc_ms: now_utc_ms,
            });
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TapeVerificationSummary {
    pub schema_version: &'static str,
    pub execution_mode: &'static str,
    pub tape_path: PathBuf,
    pub frame_count: usize,
    pub unique_games: usize,
    pub intermission_observations: usize,
    pub live_active_observations: usize,
    pub pregame_observations: usize,
    pub tail_frame_sha256: String,
    pub state_machine_synced: bool,
    pub shadow_fills_count: usize,
    pub resting_dip_quotes_count: usize,
}

fn compute_tape_frame_hash(frame: &NbaL2TapeFrame) -> Result<String> {
    let mut val = serde_json::to_value(frame)?;
    if let Value::Object(ref mut m) = val {
        m.remove("frame_sha256");
    }
    Ok(sha256_jcs_value(&val))
}

fn compute_ontology_journal_entry_hash(entry: &OntologyQuoteJournalEntry) -> Result<String> {
    let mut val = serde_json::to_value(entry)?;
    if let Value::Object(ref mut m) = val {
        m.remove("entry_sha256");
    }
    Ok(sha256_jcs_value(&val))
}

fn recover_ontology_journal_tail_commit_boundary(
    journal_path: &Path,
    state_path: &Path,
) -> Result<()> {
    if !journal_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(journal_path)
        .with_context(|| format!("failed reading {}", journal_path.display()))?;
    if bytes.is_empty() || bytes.ends_with(b"\n") {
        return Ok(());
    }
    let split_pos = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|idx| idx + 1)
        .unwrap_or(0);
    let tail_slice = &bytes[split_pos..];
    let tail_is_complete_entry = std::str::from_utf8(tail_slice)
        .ok()
        .and_then(|s| serde_json::from_str::<OntologyQuoteJournalEntry>(s.trim()).ok())
        .is_some_and(|entry| {
            !entry.entry_sha256.is_empty()
                && compute_ontology_journal_entry_hash(&entry)
                    .is_ok_and(|h| h == entry.entry_sha256)
        });

    if !tail_is_complete_entry && state_path.exists() {
        let loaded: InPlayShadowStateMachine =
            serde_json::from_str(&fs::read_to_string(state_path)?)?;
        if loaded.applied_ontology_journal_seq > 0 {
            let prefix_str = std::str::from_utf8(&bytes[..split_pos]).with_context(|| {
                format!(
                    "non-UTF8 prefix in {} before corrupted tail; refusing to truncate",
                    journal_path.display()
                )
            })?;
            let mut checkpoint_in_prefix = false;
            for line in prefix_str.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<OntologyQuoteJournalEntry>(trimmed) {
                    if entry.entry_seq == loaded.applied_ontology_journal_seq
                        && entry.entry_sha256 == loaded.last_ontology_journal_sha256
                        && compute_ontology_journal_entry_hash(&entry)
                            .is_ok_and(|h| h == entry.entry_sha256)
                    {
                        checkpoint_in_prefix = true;
                        break;
                    }
                }
            }
            if !checkpoint_in_prefix {
                bail!(
                    "refusing to truncate corrupted tail of {}: state journal checkpoint seq={} ('{}') is not present in preserved prefix",
                    journal_path.display(),
                    loaded.applied_ontology_journal_seq,
                    loaded.last_ontology_journal_sha256
                );
            }
        }
    }

    let mut fh = OpenOptions::new()
        .read(true)
        .write(true)
        .open(journal_path)
        .with_context(|| format!("failed opening {} for tail recovery", journal_path.display()))?;
    if tail_is_complete_entry {
        fh.seek(SeekFrom::End(0))?;
        fh.write_all(b"\n")?;
    } else {
        fh.set_len(split_pos as u64)?;
    }
    fh.sync_all()?;
    Ok(())
}

fn read_and_verify_ontology_quote_journal(tape_dir: &Path) -> Result<Vec<OntologyQuoteJournalEntry>> {
    let journal_path = tape_dir.join("ontology_quote_events.jsonl");
    if !journal_path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(&journal_path)
        .with_context(|| format!("failed opening {}", journal_path.display()))?;
    let reader = BufReader::new(file);
    let mut expected_prev = "0".repeat(64);
    let mut entries = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.with_context(|| {
            format!("failed reading line {} of ontology_quote_events.jsonl", idx + 1)
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: OntologyQuoteJournalEntry = serde_json::from_str(trimmed).with_context(|| {
            format!("invalid JSON at line {} of ontology_quote_events.jsonl", idx + 1)
        })?;
        if entry.schema_version != ONTOLOGY_QUOTE_JOURNAL_SCHEMA_VERSION {
            bail!(
                "Unsupported ontology quote journal schema_version '{}' at line {}",
                entry.schema_version,
                idx + 1
            );
        }
        if entry.execution_mode != EXECUTION_MODE {
            bail!(
                "Invalid execution_mode '{}' at line {} of ontology_quote_events.jsonl",
                entry.execution_mode,
                idx + 1
            );
        }
        let expected_seq = entries.len() + 1;
        if entry.entry_seq != expected_seq {
            bail!(
                "Ontology quote journal sequence gap at line {}: expected {}, got {}",
                idx + 1,
                expected_seq,
                entry.entry_seq
            );
        }
        if entry.prev_entry_sha256 != expected_prev {
            bail!(
                "Ontology quote journal hash-chain break at line {}: expected prev {}, got {}",
                idx + 1,
                expected_prev,
                entry.prev_entry_sha256
            );
        }
        let actual_hash = compute_ontology_journal_entry_hash(&entry)?;
        if actual_hash != entry.entry_sha256 {
            bail!(
                "Ontology quote journal SHA-256 tamper detected at line {}: expected {}, got {}",
                idx + 1,
                actual_hash,
                entry.entry_sha256
            );
        }
        expected_prev = entry.entry_sha256.clone();
        entries.push(entry);
    }
    Ok(entries)
}

struct TapeDirLock {
    file: File,
}

impl Drop for TapeDirLock {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.file);
    }
}

fn acquire_tape_lock(tape_dir: &Path) -> Result<TapeDirLock> {
    ensure_real_directory(tape_dir)
        .with_context(|| format!("failed ensuring L2 tape directory {}", tape_dir.display()))?;
    let lock_path = tape_dir.join(".l2_tape.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed opening L2 tape lock {}", lock_path.display()))?;
    fs4::FileExt::try_lock(&file)
        .with_context(|| format!("another writer holds L2 tape lock {}", lock_path.display()))?;
    Ok(TapeDirLock { file })
}

/// Verifies the full RFC-8785 JCS SHA-256 hash chain of `l2_tape.jsonl` fail-closed.
pub fn verify_l2_tape_chain(
    tape_dir: &Path,
) -> Result<(TapeVerificationSummary, Vec<NbaL2TapeFrame>)> {
    let tape_path = tape_dir.join("l2_tape.jsonl");
    if !tape_path.exists() {
        bail!("Missing l2_tape.jsonl in {}", tape_dir.display());
    }
    let file = File::open(&tape_path)
        .with_context(|| format!("failed opening {}", tape_path.display()))?;
    let reader = BufReader::new(file);

    let mut expected_prev = "0".repeat(64);
    let mut frames = Vec::new();
    let mut unique_games = std::collections::BTreeSet::new();
    let mut intermission_obs = 0usize;
    let mut live_obs = 0usize;
    let mut pregame_obs = 0usize;

    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res
            .with_context(|| format!("failed reading line {} of l2_tape.jsonl", idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: NbaL2TapeFrame = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSON at line {} of l2_tape.jsonl", idx + 1))?;
        if frame.schema_version != L2_TAPE_SCHEMA_VERSION {
            bail!(
                "Unsupported L2 tape schema_version '{}' at line {}",
                frame.schema_version,
                idx + 1
            );
        }
        if frame.execution_mode != EXECUTION_MODE {
            bail!(
                "Invalid execution_mode '{}' at line {}",
                frame.execution_mode,
                idx + 1
            );
        }
        if frame.prev_frame_sha256 != expected_prev {
            bail!(
                "L2 tape hash-chain break at line {}: expected prev {}, got {}",
                idx + 1,
                expected_prev,
                frame.prev_frame_sha256
            );
        }
        let actual_hash = compute_tape_frame_hash(&frame)?;
        if actual_hash != frame.frame_sha256 {
            bail!(
                "L2 tape SHA-256 tamper detected at line {}: expected {}, got {}",
                idx + 1,
                actual_hash,
                frame.frame_sha256
            );
        }
        for g in &frame.games {
            unique_games.insert(g.poly_slug.clone());
            match g.phase {
                InPlayShadowPhase::InPlayDeadBallIntermission => intermission_obs += 1,
                InPlayShadowPhase::InPlayLiveActive => live_obs += 1,
                InPlayShadowPhase::PreGameObserving => pregame_obs += 1,
                _ => {}
            }
        }
        expected_prev = frame.frame_sha256.clone();
        frames.push(frame);
    }

    if frames.is_empty() {
        bail!("Empty l2_tape.jsonl in {}", tape_dir.display());
    }
    let journal = read_and_verify_ontology_quote_journal(tape_dir)?;

    let state_path = tape_dir.join("inplay_shadow_state.json");
    let (state_synced, fills_cnt, resting_cnt) = if state_path.exists() {
        let state: InPlayShadowStateMachine =
            serde_json::from_str(&fs::read_to_string(&state_path)?)?;
        (
            state.last_frame_sha256 == expected_prev
                && state.applied_ontology_journal_seq == journal.len(),
            state.shadow_fills.len(),
            state.resting_dip_quotes.len(),
        )
    } else {
        (false, 0, 0)
    };

    Ok((
        TapeVerificationSummary {
            schema_version: L2_TAPE_SCHEMA_VERSION,
            execution_mode: EXECUTION_MODE,
            tape_path,
            frame_count: frames.len(),
            unique_games: unique_games.len(),
            intermission_observations: intermission_obs,
            live_active_observations: live_obs,
            pregame_observations: pregame_obs,
            tail_frame_sha256: expected_prev,
            state_machine_synced: state_synced,
            shadow_fills_count: fills_cnt,
            resting_dip_quotes_count: resting_cnt,
        },
        frames,
    ))
}

/// Recovers an uncommitted partial tail record (bytes after the last `\n` that are not a valid
/// complete JSON frame) or repairs a missing trailing `\n` on a valid tail record before append.
/// Never truncates `l2_tape.jsonl` unless the preserved `\n`-committed prefix still satisfies
/// any existing `inplay_shadow_state.json` checkpoint (fail-closed preservation of disk evidence).
fn recover_tail_commit_boundary(tape_path: &Path, state_path: &Path) -> Result<()> {
    if !tape_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(tape_path)
        .with_context(|| format!("failed reading {} for tail recovery", tape_path.display()))?;
    if bytes.is_empty() || bytes.last() == Some(&b'\n') {
        return Ok(());
    }
    let split_pos = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |idx| idx + 1);
    let tail_slice = &bytes[split_pos..];
    let tail_is_complete_frame = std::str::from_utf8(tail_slice)
        .ok()
        .and_then(|s| serde_json::from_str::<NbaL2TapeFrame>(s.trim()).ok())
        .is_some_and(|frame| {
            compute_tape_frame_hash(&frame).is_ok_and(|h| h == frame.frame_sha256)
        });

    if !tail_is_complete_frame && state_path.exists() {
        let loaded: InPlayShadowStateMachine =
            serde_json::from_str(&fs::read_to_string(state_path)?)?;
        let genesis = "0".repeat(64);
        if !loaded.last_frame_sha256.is_empty() && loaded.last_frame_sha256 != genesis {
            let prefix_str = std::str::from_utf8(&bytes[..split_pos]).with_context(|| {
                format!(
                    "non-UTF8 prefix in {} before corrupted tail; refusing to truncate",
                    tape_path.display()
                )
            })?;
            let mut checkpoint_in_prefix = false;
            for line in prefix_str.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(frame) = serde_json::from_str::<NbaL2TapeFrame>(trimmed) {
                    if frame.frame_sha256 == loaded.last_frame_sha256
                        && compute_tape_frame_hash(&frame).is_ok_and(|h| h == frame.frame_sha256)
                    {
                        checkpoint_in_prefix = true;
                        break;
                    }
                }
            }
            if !checkpoint_in_prefix {
                bail!(
                    "refusing to truncate corrupted tail of {}: state checkpoint '{}' is not present in the preserved prefix",
                    tape_path.display(),
                    loaded.last_frame_sha256
                );
            }
        }
    }

    let mut fh = OpenOptions::new()
        .read(true)
        .write(true)
        .open(tape_path)
        .with_context(|| format!("failed opening {} for tail recovery", tape_path.display()))?;
    if tail_is_complete_frame {
        fh.seek(SeekFrom::End(0))?;
        fh.write_all(b"\n")?;
    } else {
        // Truncate uncommitted partial crash tail back to the last `\n`-committed frame boundary
        fh.set_len(split_pos as u64)?;
    }
    fh.sync_all()?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TapeFileIdentityStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl TapeFileIdentityStamp {
    fn capture(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

/// In-process verified watermark for `l2_tape.jsonl` held by a single long-running daemon.
/// Records both OS file identity/version (`dev`, `ino`, `len`, `mtime`, `ctime`) and a
/// cryptographic raw-byte SHA-256 digest of the verified tape so steady-state appends skip O(N)
/// JSON+JCS parsing while detecting any historical-frame mutation (including equal-length
/// in-place overwrites) and falling back to full line-1 RFC-8785 verification fail-closed.
#[derive(Debug, Clone, Default)]
pub struct VerifiedTapeWatermark {
    file_identity: Option<TapeFileIdentityStamp>,
    file_raw_sha256: Option<RawFileSha256>,
    tail_frame_sha256: String,
}

impl VerifiedTapeWatermark {
    fn clear(&mut self) {
        self.file_identity = None;
        self.file_raw_sha256 = None;
        self.tail_frame_sha256.clear();
    }

    fn record_from_disk(&mut self, path: &Path, tail_frame_sha256: String) {
        if tail_frame_sha256.is_empty() {
            self.clear();
            return;
        }
        let Some(identity) = TapeFileIdentityStamp::capture(path) else {
            self.clear();
            return;
        };
        let Ok(Some((len, digest))) = RawFileSha256::read(path) else {
            self.clear();
            return;
        };
        if len != identity.len {
            self.clear();
            return;
        }
        self.file_identity = Some(identity);
        self.file_raw_sha256 = Some(digest);
        self.tail_frame_sha256 = tail_frame_sha256;
    }

    fn advance_after_append(
        &mut self,
        path: &Path,
        appended_bytes: &[u8],
        new_tail_sha256: String,
    ) {
        if let Some(digest) = &mut self.file_raw_sha256 {
            digest.extend(appended_bytes);
            if let Some(identity) = TapeFileIdentityStamp::capture(path) {
                self.file_identity = Some(identity);
                self.tail_frame_sha256 = new_tail_sha256;
                return;
            }
        }
        self.record_from_disk(path, new_tail_sha256);
    }
}

fn try_load_caught_up_shadow_state_from_watermark(
    tape_dir: &Path,
    journal: &[OntologyQuoteJournalEntry],
    watermark: &VerifiedTapeWatermark,
) -> Option<(String, InPlayShadowStateMachine)> {
    if watermark.tail_frame_sha256.is_empty() {
        return None;
    }
    let (Some(expected_id), Some(expected_raw_sha)) =
        (&watermark.file_identity, &watermark.file_raw_sha256)
    else {
        return None;
    };
    let tape_path = tape_dir.join("l2_tape.jsonl");
    let state_path = tape_dir.join("inplay_shadow_state.json");
    let current_id = TapeFileIdentityStamp::capture(&tape_path)?;
    if &current_id != expected_id || current_id.len == 0 || !state_path.exists() {
        return None;
    }
    let loaded: InPlayShadowStateMachine =
        serde_json::from_str(&fs::read_to_string(&state_path).ok()?).ok()?;
    if loaded.last_frame_sha256 != watermark.tail_frame_sha256 {
        return None;
    }
    if loaded.applied_ontology_journal_seq != journal.len() {
        return None;
    }
    if journal.is_empty() && state_has_ontology_quote_history(&loaded) {
        return None;
    }
    if loaded.applied_ontology_journal_seq > 0
        && journal[loaded.applied_ontology_journal_seq - 1].entry_sha256
            != loaded.last_ontology_journal_sha256
    {
        return None;
    }
    if !expected_raw_sha.matches(&tape_path, expected_id.len) {
        return None;
    }
    Some((watermark.tail_frame_sha256.clone(), loaded))
}

/// Appends one verified L2 orderbook tape frame to `l2_tape.jsonl` and atomically updates
/// `inplay_shadow_state.json` under an exclusive file lock.
pub fn persist_l2_tape_frame(
    tape_dir: &Path,
    date_iso: &str,
    captured_utc_ms: i64,
    games: Vec<NbaL2GameTapeRecord>,
) -> Result<(NbaL2TapeFrame, InPlayShadowStateMachine)> {
    persist_l2_tape_frame_inner(tape_dir, date_iso, captured_utc_ms, games, None, None)
}

/// Daemon fast-path variant of `persist_l2_tape_frame` using an O(1) tail-verified
/// `VerifiedTapeWatermark`, automatically falling back to full line-1 verification on any drift.
pub fn persist_l2_tape_frame_cached(
    tape_dir: &Path,
    date_iso: &str,
    captured_utc_ms: i64,
    games: Vec<NbaL2GameTapeRecord>,
    watermark: &mut VerifiedTapeWatermark,
) -> Result<(NbaL2TapeFrame, InPlayShadowStateMachine)> {
    persist_l2_tape_frame_inner(
        tape_dir,
        date_iso,
        captured_utc_ms,
        games,
        None,
        Some(watermark),
    )
}

/// Persists a fail-closed acquisition-failure frame into `l2_tape.jsonl` and cancels all resting
/// L2 Shadow dip quotes in `inplay_shadow_state.json` under the exclusive tape lock.
pub fn persist_l2_tape_acquisition_failure_cancel(
    tape_dir: &Path,
    date_iso: &str,
    captured_utc_ms: i64,
    reason: &str,
) -> Result<(NbaL2TapeFrame, InPlayShadowStateMachine)> {
    persist_l2_tape_frame_inner(
        tape_dir,
        date_iso,
        captured_utc_ms,
        Vec::new(),
        Some(reason.to_owned()),
        None,
    )
}

/// Daemon fast-path variant of `persist_l2_tape_acquisition_failure_cancel`.
pub fn persist_l2_tape_acquisition_failure_cancel_cached(
    tape_dir: &Path,
    date_iso: &str,
    captured_utc_ms: i64,
    reason: &str,
    watermark: &mut VerifiedTapeWatermark,
) -> Result<(NbaL2TapeFrame, InPlayShadowStateMachine)> {
    persist_l2_tape_frame_inner(
        tape_dir,
        date_iso,
        captured_utc_ms,
        Vec::new(),
        Some(reason.to_owned()),
        Some(watermark),
    )
}

fn apply_ontology_journal_entry_to_state(
    state: &mut InPlayShadowStateMachine,
    entry: &OntologyQuoteJournalEntry,
) -> Result<(usize, usize)> {
    if entry.entry_seq != state.applied_ontology_journal_seq + 1 {
        bail!(
            "Ontology quote journal seq mismatch during replay: expected {}, got {}",
            state.applied_ontology_journal_seq + 1,
            entry.entry_seq
        );
    }
    if entry.after_frame_sha256 != state.last_frame_sha256 {
        bail!(
            "Ontology quote journal frame anchor mismatch at seq {}: expected '{}', got '{}'",
            entry.entry_seq,
            state.last_frame_sha256,
            entry.after_frame_sha256
        );
    }
    let revoked =
        revoke_unapproved_ontology_quotes_in_state(state, &entry.decisions, entry.recorded_utc_ms);
    let mut armed = 0usize;
    if entry.op == OntologyQuoteJournalOp::ReconcileAndArm {
        for dec in &entry.decisions {
            if !is_approved_ontology_deadball_decision(dec) {
                continue;
            }
            if state.game_phases.get(&dec.poly_slug)
                != Some(&InPlayShadowPhase::InPlayDeadBallIntermission)
            {
                continue;
            }
            let quote_key = format!("ontology-deadball:{}:{}", dec.poly_slug, dec.outcome_team);
            let already_filled = state.shadow_fills.iter().any(|f| f.quote_key == quote_key);
            if already_filled {
                continue;
            }
            state.arm_deadball_intermission_quote(
                ShadowDipLimitQuote {
                    quote_key,
                    poly_slug: dec.poly_slug.clone(),
                    team: dec.outcome_team.clone(),
                    token_id: dec.token_id.clone(),
                    limit_bid_price: dec.maker_bid_quote,
                    notional_usd: dec.recommended_usd,
                    allow_inplay_dip_fill: true,
                    armed_utc_ms: entry.recorded_utc_ms,
                },
                dec.cancel_before_live_resume,
            )?;
            armed += 1;
        }
    }
    state.applied_ontology_journal_seq = entry.entry_seq;
    state.last_ontology_journal_sha256 = entry.entry_sha256.clone();
    Ok((armed, revoked))
}

fn drain_matching_ontology_journal_entries(
    state: &mut InPlayShadowStateMachine,
    journal: &[OntologyQuoteJournalEntry],
) -> Result<bool> {
    let mut applied_any = false;
    while state.applied_ontology_journal_seq < journal.len() {
        let next_entry = &journal[state.applied_ontology_journal_seq];
        if next_entry.after_frame_sha256 != state.last_frame_sha256 {
            break;
        }
        apply_ontology_journal_entry_to_state(state, next_entry)?;
        applied_any = true;
    }
    Ok(applied_any)
}

fn state_has_ontology_quote_history(state: &InPlayShadowStateMachine) -> bool {
    state.applied_ontology_journal_seq > 0
        || !state.last_ontology_journal_sha256.is_empty()
        || state
            .resting_dip_quotes
            .keys()
            .any(|k| k.starts_with("ontology-deadball:"))
        || state
            .shadow_fills
            .iter()
            .any(|f| f.quote_key.starts_with("ontology-deadball:"))
        || state
            .cancel_events
            .iter()
            .any(|c| c.quote_key.starts_with("ontology-deadball:"))
}

fn load_caught_up_shadow_state(
    tape_dir: &Path,
    watermark: Option<&mut VerifiedTapeWatermark>,
) -> Result<(String, InPlayShadowStateMachine, Vec<OntologyQuoteJournalEntry>, bool)> {
    let tape_path = tape_dir.join("l2_tape.jsonl");
    let journal_path = tape_dir.join("ontology_quote_events.jsonl");
    let state_path = tape_dir.join("inplay_shadow_state.json");

    recover_ontology_journal_tail_commit_boundary(&journal_path, &state_path)?;
    let journal = read_and_verify_ontology_quote_journal(tape_dir)?;

    if let Some(wm) = watermark.as_deref() {
        if let Some((tail_sha, sm)) =
            try_load_caught_up_shadow_state_from_watermark(tape_dir, &journal, wm)
        {
            return Ok((tail_sha, sm, journal, false));
        }
    }

    recover_tail_commit_boundary(&tape_path, &state_path)?;

    if tape_path.exists() && fs::metadata(&tape_path)?.len() > 0 {
        let (summary, frames) = verify_l2_tape_chain(tape_dir)?;
        let mut caught_up = false;
        let mut sm = if state_path.exists() {
            let mut loaded: InPlayShadowStateMachine =
                serde_json::from_str(&fs::read_to_string(&state_path)?)?;
            if journal.is_empty() && state_has_ontology_quote_history(&loaded) {
                bail!(
                    "ontology_quote_events.jsonl is missing or empty while inplay_shadow_state.json records ontology-deadball quote history; refusing to lose ontology quote audit trail"
                );
            }
            if loaded.applied_ontology_journal_seq > journal.len() {
                bail!(
                    "inplay_shadow_state.json applied_ontology_journal_seq={} exceeds ontology_quote_events.jsonl len={}; refusing to truncate shadow history",
                    loaded.applied_ontology_journal_seq,
                    journal.len()
                );
            }
            if loaded.applied_ontology_journal_seq > 0
                && journal[loaded.applied_ontology_journal_seq - 1].entry_sha256
                    != loaded.last_ontology_journal_sha256
            {
                bail!(
                    "inplay_shadow_state.json ontology journal checkpoint '{}' mismatch at seq {}; refusing to overwrite shadow history",
                    loaded.last_ontology_journal_sha256,
                    loaded.applied_ontology_journal_seq
                );
            }
            if loaded.last_frame_sha256 == summary.tail_frame_sha256 {
                if drain_matching_ontology_journal_entries(&mut loaded, &journal)? {
                    caught_up = true;
                }
                loaded
            } else if loaded.last_frame_sha256.is_empty() {
                let _ = drain_matching_ontology_journal_entries(&mut loaded, &journal)?;
                for f in &frames {
                    loaded.reconcile_frame(f);
                    let _ = drain_matching_ontology_journal_entries(&mut loaded, &journal)?;
                }
                caught_up = true;
                loaded
            } else if let Some(checkpoint_idx) = frames
                .iter()
                .position(|f| f.frame_sha256 == loaded.last_frame_sha256)
            {
                let _ = drain_matching_ontology_journal_entries(&mut loaded, &journal)?;
                // Preserve verified checkpoint history (resting quotes, fills, cancels) and
                // replay ONLY the frames and ontology quote events appended after the checkpoint.
                for f in &frames[(checkpoint_idx + 1)..] {
                    loaded.reconcile_frame(f);
                    let _ = drain_matching_ontology_journal_entries(&mut loaded, &journal)?;
                }
                caught_up = true;
                loaded
            } else {
                bail!(
                    "inplay_shadow_state.json checkpoint '{}' not found in verified l2_tape.jsonl; refusing to overwrite shadow history",
                    loaded.last_frame_sha256
                );
            }
        } else {
            let mut replayed = InPlayShadowStateMachine::default();
            let _ = drain_matching_ontology_journal_entries(&mut replayed, &journal)?;
            for f in &frames {
                replayed.reconcile_frame(f);
                let _ = drain_matching_ontology_journal_entries(&mut replayed, &journal)?;
            }
            caught_up = true;
            replayed
        };
        if sm.applied_ontology_journal_seq != journal.len() {
            let next_unapplied = &journal[sm.applied_ontology_journal_seq];
            bail!(
                "ontology_quote_events.jsonl entry seq={} references unknown or out-of-order after_frame_sha256 '{}'",
                next_unapplied.entry_seq,
                next_unapplied.after_frame_sha256
            );
        }
        if sm.last_frame_sha256.is_empty() {
            sm.last_frame_sha256 = summary.tail_frame_sha256.clone();
            caught_up = true;
        }
        if let Some(wm) = watermark {
            wm.record_from_disk(&tape_path, summary.tail_frame_sha256.clone());
        }
        Ok((summary.tail_frame_sha256, sm, journal, caught_up))
    } else {
        let genesis = "0".repeat(64);
        if !journal.is_empty() {
            bail!(
                "l2_tape.jsonl is missing or empty while ontology_quote_events.jsonl holds {} committed quote events; refusing to reset shadow history",
                journal.len()
            );
        }
        if state_path.exists() {
            let loaded: InPlayShadowStateMachine =
                serde_json::from_str(&fs::read_to_string(&state_path)?)?;
            let has_prior_history = (!loaded.last_frame_sha256.is_empty()
                && loaded.last_frame_sha256 != genesis)
                || loaded.frame_count > 0
                || state_has_ontology_quote_history(&loaded)
                || !loaded.shadow_fills.is_empty()
                || !loaded.cancel_events.is_empty()
                || !loaded.resting_dip_quotes.is_empty();
            if has_prior_history {
                bail!(
                    "l2_tape.jsonl is missing or empty while inplay_shadow_state.json holds existing checkpoint '{}'; refusing to reset shadow history",
                    loaded.last_frame_sha256
                );
            }
            Ok((genesis, loaded, journal, false))
        } else {
            Ok((genesis, InPlayShadowStateMachine::default(), journal, false))
        }
    }
}

fn persist_l2_tape_frame_inner(
    tape_dir: &Path,
    date_iso: &str,
    captured_utc_ms: i64,
    games: Vec<NbaL2GameTapeRecord>,
    acquisition_error: Option<String>,
    mut watermark: Option<&mut VerifiedTapeWatermark>,
) -> Result<(NbaL2TapeFrame, InPlayShadowStateMachine)> {
    let _lock = acquire_tape_lock(tape_dir)?;
    let tape_path = tape_dir.join("l2_tape.jsonl");
    let state_path = tape_dir.join("inplay_shadow_state.json");

    let (prev_hash, mut state, _, _) =
        load_caught_up_shadow_state(tape_dir, watermark.as_deref_mut())?;

    let mut frame = NbaL2TapeFrame {
        schema_version: L2_TAPE_SCHEMA_VERSION.to_owned(),
        execution_mode: EXECUTION_MODE.to_owned(),
        date_iso: date_iso.to_owned(),
        captured_utc_ms,
        prev_frame_sha256: prev_hash,
        frame_sha256: String::new(),
        acquisition_error,
        games,
    };
    frame.frame_sha256 = compute_tape_frame_hash(&frame)?;

    let line = format!("{}\n", serde_json::to_string(&frame)?);
    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&tape_path)
        .with_context(|| format!("failed opening {} for append", tape_path.display()))?;
    fh.write_all(line.as_bytes())
        .with_context(|| format!("failed writing L2 tape frame to {}", tape_path.display()))?;
    fh.sync_all()
        .with_context(|| format!("failed fsyncing {}", tape_path.display()))?;

    state.reconcile_frame(&frame);
    write_json_atomic(&state_path, &json!(state), WritePolicy::default())
        .with_context(|| format!("failed writing {}", state_path.display()))?;

    if let Some(wm) = watermark {
        wm.advance_after_append(&tape_path, line.as_bytes(), frame.frame_sha256.clone());
    }

    Ok((frame, state))
}

fn is_approved_ontology_deadball_decision(
    dec: &super::inplay_ontology::OntologyAdjudicatedInPlayDecision,
) -> bool {
    dec.validation_passed
        && dec.recommended_disposition == "shadow_candidate"
        && dec.recommended_execution_tier == "maker_zero_fee_bid"
        && dec.recommended_usd > 0.0
}

fn revoke_unapproved_ontology_quotes_in_state(
    state: &mut InPlayShadowStateMachine,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
) -> usize {
    let approved_keys: std::collections::BTreeSet<String> = decisions
        .iter()
        .filter(|dec| is_approved_ontology_deadball_decision(dec))
        .map(|dec| format!("ontology-deadball:{}:{}", dec.poly_slug, dec.outcome_team))
        .collect();
    let stale_keys: Vec<String> = state
        .resting_dip_quotes
        .keys()
        .filter(|qk| qk.starts_with("ontology-deadball:") && !approved_keys.contains(*qk))
        .cloned()
        .collect();
    let mut revoked = 0usize;
    for qk in stale_keys {
        state.resting_dip_quotes.remove(&qk);
        state.deadball_only_quote_keys.remove(&qk);
        state.cancel_events.push(ShadowCancelEvent {
            quote_key: qk,
            reason: "ontology_reassessment_revoked".to_owned(),
            canceled_utc_ms: now_utc_ms,
        });
        revoked += 1;
    }
    revoked
}

fn append_and_apply_ontology_journal_op(
    tape_dir: &Path,
    op: OntologyQuoteJournalOp,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
    watermark: Option<&mut VerifiedTapeWatermark>,
) -> Result<(usize, usize)> {
    let _lock = acquire_tape_lock(tape_dir)?;
    let state_path = tape_dir.join("inplay_shadow_state.json");
    let tape_path = tape_dir.join("l2_tape.jsonl");
    let journal_path = tape_dir.join("ontology_quote_events.jsonl");
    if !state_path.exists()
        && !journal_path.exists()
        && (!tape_path.exists() || fs::metadata(&tape_path)?.len() == 0)
    {
        return Ok((0, 0));
    }
    let (_, mut state, journal, caught_up) = load_caught_up_shadow_state(tape_dir, watermark)?;

    let approved_keys: std::collections::BTreeSet<String> = decisions
        .iter()
        .filter(|dec| is_approved_ontology_deadball_decision(dec))
        .map(|dec| format!("ontology-deadball:{}:{}", dec.poly_slug, dec.outcome_team))
        .collect();
    let would_revoke = state
        .resting_dip_quotes
        .keys()
        .any(|qk| qk.starts_with("ontology-deadball:") && !approved_keys.contains(qk));
    let would_arm = op == OntologyQuoteJournalOp::ReconcileAndArm
        && decisions.iter().any(|dec| {
            is_approved_ontology_deadball_decision(dec)
                && state.game_phases.get(&dec.poly_slug)
                    == Some(&InPlayShadowPhase::InPlayDeadBallIntermission)
                && !state
                    .shadow_fills
                    .iter()
                    .any(|f| f.quote_key == format!("ontology-deadball:{}:{}", dec.poly_slug, dec.outcome_team))
        });

    if !would_revoke && !would_arm {
        if caught_up {
            write_json_atomic(&state_path, &json!(state), WritePolicy::default())
                .with_context(|| format!("failed writing {}", state_path.display()))?;
        }
        return Ok((0, 0));
    }
    if state.last_frame_sha256.is_empty() {
        bail!("Refusing to journal ontology quote decision before first L2 tape frame exists");
    }

    let prev_entry_sha256 = journal
        .last()
        .map(|e| e.entry_sha256.clone())
        .unwrap_or_else(|| "0".repeat(64));
    let mut entry = OntologyQuoteJournalEntry {
        schema_version: ONTOLOGY_QUOTE_JOURNAL_SCHEMA_VERSION.to_owned(),
        execution_mode: EXECUTION_MODE.to_owned(),
        entry_seq: journal.len() + 1,
        after_frame_sha256: state.last_frame_sha256.clone(),
        recorded_utc_ms: now_utc_ms,
        op,
        decisions: decisions.to_vec(),
        prev_entry_sha256,
        entry_sha256: String::new(),
    };
    entry.entry_sha256 = compute_ontology_journal_entry_hash(&entry)?;

    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&journal_path)
        .with_context(|| format!("failed opening {} for append", journal_path.display()))?;
    writeln!(fh, "{}", serde_json::to_string(&entry)?)
        .with_context(|| format!("failed writing {}", journal_path.display()))?;
    fh.sync_all()
        .with_context(|| format!("failed fsyncing {}", journal_path.display()))?;

    let (armed, revoked) = apply_ontology_journal_entry_to_state(&mut state, &entry)?;
    write_json_atomic(&state_path, &json!(state), WritePolicy::default())
        .with_context(|| format!("failed writing {}", state_path.display()))?;
    Ok((armed, revoked))
}

/// Immediately revokes any previously armed `ontology-deadball:*` quotes that are no longer
/// approved by the latest `MondayV3 3.8.0` Ontology evaluation (replaying any committed,
/// uncheckpointed L2 tape frames & journal entries first, durably journaling the revocation in
/// `ontology_quote_events.jsonl`, and applying it BEFORE the current frame's L2 fill check).
pub fn revoke_unapproved_ontology_dead_ball_quotes(
    tape_dir: &Path,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
) -> Result<usize> {
    let (_armed, revoked) = append_and_apply_ontology_journal_op(
        tape_dir,
        OntologyQuoteJournalOp::RevokeUnapproved,
        decisions,
        now_utc_ms,
        None,
    )?;
    Ok(revoked)
}

/// Daemon fast-path variant of `revoke_unapproved_ontology_dead_ball_quotes`.
pub fn revoke_unapproved_ontology_dead_ball_quotes_cached(
    tape_dir: &Path,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
    watermark: &mut VerifiedTapeWatermark,
) -> Result<usize> {
    let (_armed, revoked) = append_and_apply_ontology_journal_op(
        tape_dir,
        OntologyQuoteJournalOp::RevokeUnapproved,
        decisions,
        now_utc_ms,
        Some(watermark),
    )?;
    Ok(revoked)
}

/// Reconciles `MondayV3 3.8.0` Ontology-adjudicated dead-ball intermission Maker quotes into
/// `ontology_quote_events.jsonl` and `inplay_shadow_state.json` under exclusive `TapeDirLock`
/// (replaying any uncheckpointed L2 tape frames & journal entries first; strictly Shadow, zero real orders).
pub fn arm_ontology_adjudicated_dead_ball_quotes(
    tape_dir: &Path,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
) -> Result<usize> {
    let (armed, _revoked) = append_and_apply_ontology_journal_op(
        tape_dir,
        OntologyQuoteJournalOp::ReconcileAndArm,
        decisions,
        now_utc_ms,
        None,
    )?;
    Ok(armed)
}

/// Daemon fast-path variant of `arm_ontology_adjudicated_dead_ball_quotes`.
pub fn arm_ontology_adjudicated_dead_ball_quotes_cached(
    tape_dir: &Path,
    decisions: &[super::inplay_ontology::OntologyAdjudicatedInPlayDecision],
    now_utc_ms: i64,
    watermark: &mut VerifiedTapeWatermark,
) -> Result<usize> {
    let (armed, _revoked) = append_and_apply_ontology_journal_op(
        tape_dir,
        OntologyQuoteJournalOp::ReconcileAndArm,
        decisions,
        now_utc_ms,
        Some(watermark),
    )?;
    Ok(armed)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod raw_file_tests {
    use super::*;

    #[test]
    fn tape_digest_rejects_same_length_overwrite_even_when_identity_matches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("l2_tape.jsonl");
        let mut file = File::create(&path)?;
        file.write_all(b"first\n")?;
        let mut watermark = VerifiedTapeWatermark::default();
        watermark.record_from_disk(&path, "first".into());
        file.write_all(b"last\n")?;
        watermark.advance_after_append(&path, b"last\n", "last".into());
        let state = InPlayShadowStateMachine {
            last_frame_sha256: "last".into(),
            frame_count: 2,
            ..Default::default()
        };
        fs::write(
            dir.path().join("inplay_shadow_state.json"),
            serde_json::to_vec(&state)?,
        )?;
        let load = |wm: &VerifiedTapeWatermark| {
            try_load_caught_up_shadow_state_from_watermark(dir.path(), &[], wm)
        };
        assert!(load(&watermark).is_some());
        file.rewind()?;
        file.write_all(b"other")?;
        // Simulate an unchanged metadata stamp to exercise the digest guard alone.
        watermark.file_identity = TapeFileIdentityStamp::capture(&path);
        assert!(load(&watermark).is_none());
        Ok(())
    }
}
