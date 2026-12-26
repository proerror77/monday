//! Real-Time Breaking NBA Injury & Starting Lineup Stream × Cross-Season Ridge RAPM
//! Instant Repricing Engine (`SHADOW_ONLY_ZERO_REAL_MONEY`).
//!
//! Subscribes to:
//! - Bluesky Jetstream official free WebSocket (`wss://jetstream2.us-east.bsky.network/subscribe`)
//!   watching verified active NBA breaking-news & starting-lineup accounts
//!   (`shamsbot.bsky.social`, `dailynbalineups.bsky.social`), extracting both post text and
//!   starting-5 image alt text.
//! - Optional X API v2 Filtered Stream (`https://api.x.com/2/tweets/search/stream`) activated
//!   ONLY when an operator supplies `--x-bearer-token-file` (never via CLI args, never logged).
//!
//! Loads an RFC-8785 JCS SHA-256-verified `monday.nba_rapm_player_table.v1` artifact, computes
//! theoretical post-news fair probabilities and hard buy-price ceilings (blocking retail
//! overshoots), and evaluates live Polymarket L2 ask books strictly in Shadow mode.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use futures::StreamExt;
use reqwest::{redirect, Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::market_data::{nba_team_code_from_label, OutcomeOrderBook};
use super::spec::{
    polymarket_v2_taker_fee_per_share, sha256_jcs_value, EXECUTION_MODE,
};

pub const RAPM_PLAYER_TABLE_SCHEMA: &str = "monday.nba_rapm_player_table.v1";

pub const DEFAULT_BLUESKY_HANDLES: &[&str] = &[
    "shamsbot.bsky.social",
    "dailynbalineups.bsky.social",
];

const ALLOWED_BLUESKY_API_HOSTS: &[&str] = &["public.api.bsky.app"];
const ALLOWED_JETSTREAM_HOSTS: &[&str] = &[
    "jetstream1.us-east.bsky.network",
    "jetstream2.us-east.bsky.network",
    "jetstream1.us-west.bsky.network",
    "jetstream2.us-west.bsky.network",
];
const ALLOWED_X_API_HOSTS: &[&str] = &["api.x.com"];

const DEFAULT_JETSTREAM_HOST: &str = "jetstream2.us-east.bsky.network";

const SUFFIX_TOKENS: &[&str] = &["jr", "sr", "ii", "iii", "iv", "v"];

const NON_INJURY_NOISE_PHRASES: &[&str] = &[
    "contract extension",
    "agreed on a",
    "to sign with",
    "signs with",
    "signing with",
    "agreeing to release",
    "waived by",
    "trade deadline",
    "traded to",
    "hall of fame",
    "draft pick",
    "retire in",
    "podcast",
    "fined $",
    "million extension",
    "two way contract",
];

const OUT_PHRASES: &[&str] = &[
    "is out",
    "ruled out",
    "has been ruled out",
    "will not play",
    "won t play",
    "wont play",
    "out tonight",
    "out for",
    "will miss",
    "sidelined",
    "scratched",
    "inactive tonight",
    "will sit",
    "not playing",
];

const OUT_NEGATION_PHRASES: &[&str] = &[
    "is not out",
    "not ruled out",
    "no longer out",
    "not sidelined",
    "not scratched",
];

const DOUBTFUL_PHRASES: &[&str] = &[
    "is doubtful",
    "listed as doubtful",
    "downgraded to doubtful",
    "doubtful to play",
    "doubtful for",
    "doubtful tonight",
];

const QUESTIONABLE_PHRASES: &[&str] = &[
    "is questionable",
    "listed as questionable",
    "downgraded to questionable",
    "questionable to play",
    "questionable for",
    "questionable tonight",
    "game time decision",
];

const AVAILABLE_PHRASES: &[&str] = &[
    "will play",
    "is available",
    "cleared to play",
    "upgraded to available",
    "expected to play",
    "will start",
    "active tonight",
    "is active",
    "available tonight",
    "available to play",
];

const AVAILABLE_NEGATION_PHRASES: &[&str] = &[
    "will not play",
    "won t play",
    "wont play",
    "not available",
    "not expected to play",
    "not cleared",
    "not active",
    "will not start",
    "won t start",
];

/// Single player valuation row from `monday.nba_rapm_player_table.v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RapmPlayerEntry {
    pub player_norm: String,
    pub display_name: String,
    pub team_abbr: String,
    pub rapm_per48: f64,
    pub expected_min_per_game: f64,
    pub vor_pts_per_game: f64,
    pub spread_impact_pts: f64,
    pub out_logit_shift: f64,
    pub typical_starter: bool,
    pub cur_season_gp: u32,
}

/// Verified, immutable Cross-Season Ridge RAPM player table loaded from disk.
#[derive(Debug, Clone)]
pub struct RapmPlayerTable {
    pub as_of_date: String,
    pub artifact_sha256: String,
    pub prior_games_used: usize,
    pub cur_games_used: usize,
    pub by_norm: HashMap<String, RapmPlayerEntry>,
    pub typical_starters_by_team: HashMap<String, Vec<RapmPlayerEntry>>,
    pub team_players: HashMap<String, Vec<String>>,
    /// Player `player_norm` keys sorted longest-first for deterministic boundary matching.
    pub sorted_names_desc: Vec<String>,
}

impl RapmPlayerTable {
    /// Loads and cryptographically verifies an RFC-8785 JCS SHA-256-sealed RAPM table.
    /// Fails closed on any schema, execution-mode, integrity, or finite-number violation.
    pub fn load_verified(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed reading RAPM table {}", path.display()))?;
        Self::from_json_str_verified(&raw)
    }

    pub fn from_json_str_verified(raw: &str) -> Result<Self> {
        let mut val: Value = serde_json::from_str(raw).context("invalid RAPM table JSON")?;
        let obj = val
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("RAPM table root must be a JSON object"))?;
        let claimed_sha = obj
            .remove("artifact_sha256")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| anyhow::anyhow!("RAPM table missing artifact_sha256"))?;
        if claimed_sha.len() != 64 || !claimed_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("RAPM table artifact_sha256 is not a valid 64-char hex digest");
        }
        let computed_sha = sha256_jcs_value(&val);
        if !computed_sha.eq_ignore_ascii_case(&claimed_sha) {
            bail!(
                "RAPM table JCS SHA-256 mismatch: claimed={claimed_sha}, computed={computed_sha}"
            );
        }

        let schema = val
            .get("schema_version")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if schema != RAPM_PLAYER_TABLE_SCHEMA {
            bail!("Unexpected RAPM table schema_version '{schema}' (expected {RAPM_PLAYER_TABLE_SCHEMA})");
        }
        let mode = val
            .get("execution_mode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if mode != EXECUTION_MODE {
            bail!("Refusing RAPM table with execution_mode='{mode}' (required {EXECUTION_MODE})");
        }

        let as_of_date = val
            .get("as_of_date")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("RAPM table missing as_of_date"))?
            .to_owned();
        let prior_games_used = val
            .get("prior_games_used")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let cur_games_used = val
            .get("cur_games_used")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let declared_count = val
            .get("player_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("RAPM table missing player_count"))?
            as usize;
        let players_val = val
            .get("players")
            .ok_or_else(|| anyhow::anyhow!("RAPM table missing players array"))?
            .clone();
        let players: Vec<RapmPlayerEntry> =
            serde_json::from_value(players_val).context("failed decoding RAPM players array")?;

        if players.is_empty() || players.len() != declared_count {
            bail!(
                "RAPM table player_count mismatch: declared={declared_count}, actual={}",
                players.len()
            );
        }

        let mut by_norm = HashMap::with_capacity(players.len());
        let mut typical_starters_by_team: HashMap<String, Vec<RapmPlayerEntry>> = HashMap::new();
        let mut team_players: HashMap<String, Vec<String>> = HashMap::new();

        for entry in players {
            if entry.player_norm.trim().is_empty() || entry.team_abbr.trim().is_empty() {
                bail!("RAPM player entry has empty player_norm or team_abbr");
            }
            if !entry.rapm_per48.is_finite()
                || !entry.expected_min_per_game.is_finite()
                || !entry.vor_pts_per_game.is_finite()
                || !entry.spread_impact_pts.is_finite()
                || !entry.out_logit_shift.is_finite()
                || entry.out_logit_shift < 0.0
                || entry.out_logit_shift > 1.5
            {
                bail!(
                    "RAPM player entry '{}' has non-finite or out-of-range numeric values",
                    entry.player_norm
                );
            }
            team_players
                .entry(entry.team_abbr.clone())
                .or_default()
                .push(entry.player_norm.clone());
            if entry.typical_starter {
                typical_starters_by_team
                    .entry(entry.team_abbr.clone())
                    .or_default()
                    .push(entry.clone());
            }
            by_norm.insert(entry.player_norm.clone(), entry);
        }

        let mut sorted_names_desc: Vec<String> = by_norm.keys().cloned().collect();
        sorted_names_desc.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        for list in typical_starters_by_team.values_mut() {
            list.sort_by(|a, b| b.out_logit_shift.total_cmp(&a.out_logit_shift));
        }

        Ok(Self {
            as_of_date,
            artifact_sha256: computed_sha,
            prior_games_used,
            cur_games_used,
            by_norm,
            typical_starters_by_team,
            team_players,
            sorted_names_desc,
        })
    }
}

/// Source transport of an incoming social breaking-news post.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocialSourceKind {
    BlueskyJetstream,
    XFilteredStream,
}

/// Normalized social post received from Bluesky Jetstream WS or X API v2 Filtered Stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingSocialPost {
    pub source_kind: SocialSourceKind,
    pub author_handle: String,
    pub post_id: String,
    pub created_utc_ms: i64,
    pub received_utc_ms: i64,
    pub text: String,
    #[serde(default)]
    pub image_alts: Vec<String>,
}

/// Injury/availability classification extracted from a breaking post.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjuryStatus {
    Out,
    Doubtful,
    Questionable,
    Available,
}

impl InjuryStatus {
    pub fn absence_weight(self) -> f64 {
        match self {
            Self::Out => 1.0,
            Self::Doubtful => 0.75,
            Self::Questionable => 0.35,
            Self::Available => 0.0,
        }
    }
}

/// Event kind distinguishing direct beat-writer injury tweets from confirmed starting-5 omissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakingEventKind {
    DirectInjuryReport,
    SurpriseLineupOmission,
}

/// Parsed breaking NBA injury/lineup signal matched against the signed RAPM table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakingInjuryEvent {
    pub kind: BreakingEventKind,
    pub source_kind: SocialSourceKind,
    pub author_handle: String,
    pub post_id: String,
    pub created_utc_ms: i64,
    pub received_utc_ms: i64,
    pub player_norm: String,
    pub display_name: String,
    pub team_abbr: String,
    #[serde(default)]
    pub opponent_hint: Option<String>,
    #[serde(default)]
    pub mentions_tonight: bool,
    pub status: InjuryStatus,
    pub absence_weight: f64,
    pub rapm_per48: f64,
    pub out_logit_shift: f64,
    pub matched_excerpt: String,
}

/// Shadow execution verdict enforcing theoretical fair-value buy ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowSnipeVerdict {
    ActionableShadowSnipe,
    OvershootBlocked,
    InsufficientEdgeOrDepth,
}

/// Instant RAPM repricing assessment against live Polymarket L2 asks and Kalshi anchor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InjuryRepricingDecision {
    pub execution_mode: String,
    pub beneficiary_team: String,
    pub affected_team: String,
    pub anchor_prob_beneficiary: f64,
    pub prior_absence_weight: f64,
    pub delta_absence_weight: f64,
    pub effective_logit_shift: f64,
    pub theoretical_fair_prob: f64,
    pub poly_best_bid: Option<f64>,
    pub poly_best_ask: Option<f64>,
    pub poly_ws_age_ms: Option<i64>,
    pub poly_v2_fee_at_ask: Option<f64>,
    pub max_buy_price_ceiling: f64,
    pub kalshi_beneficiary_mid: Option<f64>,
    pub net_edge_bps_at_best_ask: Option<f64>,
    pub fillable_usd_under_ceiling: f64,
    pub vwap_under_ceiling: Option<f64>,
    pub verdict: ShadowSnipeVerdict,
    pub reason: String,
}

/// Folds common NBA diacritics to ASCII and normalizes text into space-delimited lowercase tokens.
pub fn normalize_text_for_matching(raw: &str) -> String {
    let mut folded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = match ch {
            'ć' | 'Ć' | 'č' | 'Č' | 'ç' | 'Ç' => 'c',
            'š' | 'Š' => 's',
            'ž' | 'Ž' => 'z',
            'đ' | 'Đ' => 'd',
            'ö' | 'Ö' | 'ó' | 'Ó' | 'ò' | 'Ò' | 'ô' | 'Ô' | 'ø' | 'Ø' => 'o',
            'ü' | 'Ü' | 'ú' | 'Ú' | 'ù' | 'Ù' | 'û' | 'Û' => 'u',
            'é' | 'É' | 'è' | 'È' | 'ê' | 'Ê' | 'ë' | 'Ë' => 'e',
            'á' | 'Á' | 'à' | 'À' | 'â' | 'Â' | 'ä' | 'Ä' | 'ā' | 'Ā' => 'a',
            'í' | 'Í' | 'ì' | 'Ì' | 'î' | 'Î' | 'ï' | 'Ï' => 'i',
            'ñ' | 'Ñ' | 'ņ' | 'Ņ' => 'n',
            'ğ' | 'Ğ' | 'ģ' | 'Ģ' => 'g',
            'ý' | 'Ý' => 'y',
            'ł' | 'Ł' => 'l',
            c if c.is_ascii_alphanumeric() => c.to_ascii_lowercase(),
            _ => ' ',
        };
        folded.push(mapped);
    }

    let raw_tokens: Vec<&str> = folded
        .split_whitespace()
        .filter(|t| !SUFFIX_TOKENS.contains(t))
        .collect();

    // Merge consecutive single-letter initials ("p j washington" -> "pj washington")
    let mut merged: Vec<String> = Vec::with_capacity(raw_tokens.len());
    let mut i = 0;
    while i < raw_tokens.len() {
        if raw_tokens[i].len() == 1
            && i + 1 < raw_tokens.len()
            && raw_tokens[i + 1].len() == 1
        {
            let mut buf = String::from(raw_tokens[i]);
            while i + 1 < raw_tokens.len() && raw_tokens[i + 1].len() == 1 {
                i += 1;
                buf.push_str(raw_tokens[i]);
            }
            merged.push(buf);
        } else {
            merged.push(raw_tokens[i].to_owned());
        }
        i += 1;
    }
    merged.join(" ")
}

fn contains_phrase_bounded(padded_haystack: &str, phrase: &str) -> bool {
    let needle = format!(" {phrase} ");
    padded_haystack.contains(&needle)
}

fn find_matching_players_in_padded(
    padded_norm: &str,
    table: &RapmPlayerTable,
) -> Vec<RapmPlayerEntry> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for pnorm in &table.sorted_names_desc {
        if pnorm.len() < 4 || !pnorm.contains(' ') {
            continue;
        }
        if contains_phrase_bounded(padded_norm, pnorm) && seen.insert(pnorm.clone()) {
            if let Some(entry) = table.by_norm.get(pnorm) {
                found.push(entry.clone());
            }
        }
    }
    found
}

fn extract_lineup_team_code(post: &IncomingSocialPost) -> Option<&'static str> {
    // Pattern 1: "🏀 12/25 Lakers Starting Lineup vs 76ers"
    let lower_text = post.text.to_ascii_lowercase();
    if let Some(pos) = lower_text.find("starting lineup") {
        let prefix = post.text[..pos].trim();
        // Check last 1..3 tokens right before "starting lineup"
        let words: Vec<&str> = prefix
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        for take in (1..=3.min(words.len())).rev() {
            let cand = words[words.len() - take..].join(" ");
            if let Some(code) = nba_team_code_from_label(&cand) {
                return Some(code);
            }
        }
    }
    // Pattern 2: alt text "Graphical lineup card for the Lakers starting 5 against the 76ers."
    for alt in &post.image_alts {
        let lower_alt = alt.to_ascii_lowercase();
        if let Some(pos) = lower_alt.find("starting 5") {
            let prefix = alt[..pos].trim();
            let words: Vec<&str> = prefix
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            for take in (1..=3.min(words.len())).rev() {
                let cand = words[words.len() - take..].join(" ");
                if let Some(code) = nba_team_code_from_label(&cand) {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn extract_opponent_hint_from_text(text: &str, player_team: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for marker in ["against the ", "against ", "vs. ", "vs ", "versus "] {
        if let Some(pos) = lower.find(marker) {
            let tail = &text[pos + marker.len()..];
            let words: Vec<&str> = tail
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .take(4)
                .collect();
            for take in (1..=3.min(words.len())).rev() {
                let cand = words[..take].join(" ");
                if let Some(code) = nba_team_code_from_label(&cand) {
                    if code != player_team {
                        return Some(code.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn post_mentions_tonight(padded_norm: &str) -> bool {
    ["tonight", "today", "christmas day", "this evening"]
        .iter()
        .any(|p| contains_phrase_bounded(padded_norm, p))
}

fn split_injury_clauses(text: &str) -> Vec<String> {
    // 1. Split on hard delimiters and contrast conjunctions ("Luka is out, but Reaves will play")
    //    while preserving abbreviations like "P.J.", "O.G.", "Jr.", "Sr.", "vs."
    const ABBREV_WORDS: &[&str] = &["jr", "sr", "st", "vs", "dr", "mr", "ms", "no", "ft", "pt"];
    let mut sentences: Vec<String> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        let is_hard_break = ch == '\n' || ch == ';';
        let is_sentence_period = if ch == '.' {
            let next_is_ws = i + 1 < chars.len() && chars[i + 1].is_whitespace();
            if !next_is_ws {
                false
            } else {
                // Inspect the alphabetic token immediately before '.'
                let mut w_end = i;
                while w_end > start && !chars[w_end - 1].is_ascii_alphanumeric() {
                    w_end -= 1;
                }
                let mut w_start = w_end;
                while w_start > start && chars[w_start - 1].is_ascii_alphanumeric() {
                    w_start -= 1;
                }
                let prev_word: String = chars[w_start..w_end]
                    .iter()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                // Single-letter initial ("P.J.", "O.G.") or known suffix ("Jr.", "Sr.", "vs.")
                !(prev_word.len() == 1 || ABBREV_WORDS.contains(&prev_word.as_str()))
            }
        } else {
            false
        };

        if is_hard_break || is_sentence_period {
            let seg: String = chars[start..i].iter().collect();
            if !seg.trim().is_empty() {
                sentences.push(seg);
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < chars.len() {
        let seg: String = chars[start..].iter().collect();
        if !seg.trim().is_empty() {
            sentences.push(seg);
        }
    }

    // 2. Further split contrast clauses (", but ", ", while ", ", whereas ", " while ", " whereas ")
    let mut clauses = Vec::new();
    for sent in sentences {
        let mut remaining = sent;
        loop {
            let low = remaining.to_ascii_lowercase();
            let split_at = [", but ", ", while ", ", whereas ", " but ", " while ", " whereas "]
                .iter()
                .filter_map(|sep| low.find(sep).map(|idx| (idx, sep.len())))
                .min_by_key(|(idx, _)| *idx);
            match split_at {
                Some((idx, sep_len)) => {
                    let left = remaining[..idx].trim();
                    if !left.is_empty() {
                        clauses.push(left.to_owned());
                    }
                    remaining = remaining[idx + sep_len..].to_owned();
                }
                None => {
                    let tail = remaining.trim();
                    if !tail.is_empty() {
                        clauses.push(tail.to_owned());
                    }
                    break;
                }
            }
        }
    }
    clauses
}

/// Returns all distinct non-negated injury statuses detected in a normalized padded clause.
fn detect_all_clause_statuses(padded_clause: &str) -> Vec<InjuryStatus> {
    let mut statuses = Vec::new();
    let has_out = OUT_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p));
    let out_negated = OUT_NEGATION_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p));
    if has_out && !out_negated {
        statuses.push(InjuryStatus::Out);
    }

    if DOUBTFUL_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p))
    {
        statuses.push(InjuryStatus::Doubtful);
    }

    if QUESTIONABLE_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p))
    {
        statuses.push(InjuryStatus::Questionable);
    }

    let has_avail = AVAILABLE_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p));
    let avail_negated = AVAILABLE_NEGATION_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(padded_clause, p));
    if has_avail && !avail_negated {
        statuses.push(InjuryStatus::Available);
    }

    statuses
}

/// Parses a live Bluesky/X post against the verified RAPM table into high-precision
/// breaking injury or surprise starting-5 omission events.
pub fn parse_breaking_nba_post(
    post: &IncomingSocialPost,
    table: &RapmPlayerTable,
) -> Vec<BreakingInjuryEvent> {
    let mut events = Vec::new();
    let mut seen_players = HashSet::new();

    // Path 1: Confirmed Starting Lineup Card (e.g. dailynbalineups.bsky.social alt text)
    let is_lineup_card = post.text.to_ascii_lowercase().contains("starting lineup")
        || post
            .image_alts
            .iter()
            .any(|a| a.to_ascii_lowercase().contains("starting 5"));
    if is_lineup_card {
        if let Some(team_code) = extract_lineup_team_code(post) {
            let mut combined = post.text.clone();
            for alt in &post.image_alts {
                combined.push(' ');
                combined.push_str(alt);
            }
            let opp_hint = extract_opponent_hint_from_text(&combined, team_code);
            let norm = normalize_text_for_matching(&combined);
            let padded = format!(" {norm} ");
            let matched = find_matching_players_in_padded(&padded, table);
            let matched_team_players: HashSet<String> = matched
                .iter()
                .filter(|p| p.team_abbr == team_code)
                .map(|p| p.player_norm.clone())
                .collect();
            // Fail closed: require >= 3 confirmed starters from this team parsed from the card
            // before flagging a missing star as a surprise omission.
            if matched_team_players.len() >= 3 {
                if let Some(starters) = table.typical_starters_by_team.get(team_code) {
                    for star in starters {
                        if !matched_team_players.contains(&star.player_norm)
                            && seen_players.insert(star.player_norm.clone())
                        {
                            events.push(BreakingInjuryEvent {
                                kind: BreakingEventKind::SurpriseLineupOmission,
                                source_kind: post.source_kind,
                                author_handle: post.author_handle.clone(),
                                post_id: post.post_id.clone(),
                                created_utc_ms: post.created_utc_ms,
                                received_utc_ms: post.received_utc_ms,
                                player_norm: star.player_norm.clone(),
                                display_name: star.display_name.clone(),
                                team_abbr: star.team_abbr.clone(),
                                opponent_hint: opp_hint.clone(),
                                mentions_tonight: true,
                                status: InjuryStatus::Out,
                                absence_weight: 0.85,
                                rapm_per48: star.rapm_per48,
                                out_logit_shift: star.out_logit_shift,
                                matched_excerpt: format!(
                                    "{} omitted from confirmed {} starting 5 ({} starters matched)",
                                    star.display_name,
                                    team_code,
                                    matched_team_players.len()
                                ),
                            });
                        }
                    }
                }
            }
        }
        return events;
    }

    // Path 2: Direct breaking injury tweet/post (Shams, Underdog, X insiders)
    let full_norm = normalize_text_for_matching(&post.text);
    let padded_full = format!(" {full_norm} ");
    let mentions_tonight = post_mentions_tonight(&padded_full);

    let has_noise = NON_INJURY_NOISE_PHRASES
        .iter()
        .any(|p| contains_phrase_bounded(&padded_full, p));
    let has_strong_out = ["ruled out", "is out for", "will not play", "out tonight"]
        .iter()
        .any(|p| contains_phrase_bounded(&padded_full, p));
    if has_noise && !has_strong_out {
        return events;
    }

    for raw_clause in split_injury_clauses(&post.text) {
        let trimmed = raw_clause.trim();
        if trimmed.len() < 10 {
            continue;
        }
        let norm_clause = normalize_text_for_matching(trimmed);
        if norm_clause.is_empty() {
            continue;
        }
        let padded_clause = format!(" {norm_clause} ");
        let statuses = detect_all_clause_statuses(&padded_clause);
        if statuses.is_empty() {
            continue;
        }
        let players = find_matching_players_in_padded(&padded_clause, table);
        if players.is_empty() {
            continue;
        }
        // Fail closed on any clause containing multiple conflicting injury statuses
        // (e.g., "was ruled out yesterday and will play tonight" or unsplit multi-player statuses)
        if statuses.len() > 1 {
            continue;
        }
        let status = statuses[0];
        for entry in players {
            if !seen_players.insert(entry.player_norm.clone()) {
                continue;
            }
            let opp_hint = extract_opponent_hint_from_text(&post.text, &entry.team_abbr);
            events.push(BreakingInjuryEvent {
                kind: BreakingEventKind::DirectInjuryReport,
                source_kind: post.source_kind,
                author_handle: post.author_handle.clone(),
                post_id: post.post_id.clone(),
                created_utc_ms: post.created_utc_ms,
                received_utc_ms: post.received_utc_ms,
                player_norm: entry.player_norm,
                display_name: entry.display_name,
                team_abbr: entry.team_abbr,
                opponent_hint: opp_hint,
                mentions_tonight,
                status,
                absence_weight: status.absence_weight(),
                rapm_per48: entry.rapm_per48,
                out_logit_shift: entry.out_logit_shift,
                matched_excerpt: trimmed.chars().take(220).collect(),
            });
        }
    }

    events
}

fn clamp_prob(p: f64) -> f64 {
    p.clamp(0.01, 0.99)
}

fn logit(p: f64) -> f64 {
    let q = clamp_prob(p);
    (q / (1.0 - q)).ln()
}

fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z).exp())
}

/// Inputs for evaluating an instant RAPM breaking-injury repricing decision.
#[derive(Debug, Clone)]
pub struct InjuryRepricingInput<'a> {
    pub event: &'a BreakingInjuryEvent,
    pub away_team: &'a str,
    pub home_team: &'a str,
    pub away_anchor_prob: f64,
    pub away_book: &'a OutcomeOrderBook,
    pub home_book: &'a OutcomeOrderBook,
    pub away_ws_age_ms: Option<i64>,
    pub home_ws_age_ms: Option<i64>,
    pub max_poly_ws_age_ms: i64,
    pub kalshi_away_mid: Option<f64>,
    pub kalshi_home_mid: Option<f64>,
    /// Previously known absence weight for `(game, player)` (`None` = no prior status observed).
    pub prior_absence_weight: Option<f64>,
    pub min_net_edge_prob: f64,
    pub min_fillable_usd: f64,
}

/// Evaluates an instant RAPM breaking-injury repricing signal against the live Polymarket
/// L2 orderbook and Kalshi anchor, enforcing WS freshness, incremental state transitions,
/// and a hard fair-value ceiling that blocks retail overshoots.
pub fn evaluate_injury_repricing(input: &InjuryRepricingInput<'_>) -> Option<InjuryRepricingDecision> {
    let InjuryRepricingInput {
        event,
        away_team,
        home_team,
        away_anchor_prob,
        away_book,
        home_book,
        away_ws_age_ms,
        home_ws_age_ms,
        max_poly_ws_age_ms,
        kalshi_away_mid,
        kalshi_home_mid,
        prior_absence_weight,
        min_net_edge_prob,
        min_fillable_usd,
    } = *input;
    if !away_anchor_prob.is_finite() || away_anchor_prob <= 0.01 || away_anchor_prob >= 0.99 {
        return None;
    }
    let player_on_away = event.team_abbr == away_team;
    let player_on_home = event.team_abbr == home_team;
    if !player_on_away && !player_on_home {
        return None;
    }

    // Compute incremental absence delta relative to previously known player status for this game.
    // Repeat confirmations of an already-recorded status yield delta = 0 (no double-counting).
    let prev_w = prior_absence_weight.unwrap_or(0.0);
    let (delta_absence, beneficiary_is_away, mag_delta) = match (prior_absence_weight, event.status) {
        (None, InjuryStatus::Available) => {
            // First explicit "Available/Will Play" update for a player without prior tracked absence:
            // conservative one-time return surprise (0.35), recorded as -0.35 so repeats delta to 0.
            (-0.35, player_on_away, 0.35)
        }
        (Some(prev), InjuryStatus::Available) if prev <= 0.0 => {
            // Already confirmed available -> duplicate confirmation
            (0.0, player_on_away, 0.0)
        }
        _ => {
            let delta = event.absence_weight - prev_w;
            if delta >= 0.0 {
                // Deterioration (e.g., Healthy -> Out or Questionable -> Out): opponent benefits
                (delta, !player_on_away, delta)
            } else {
                // Upgrade (e.g., Doubtful/Out -> Questionable/Available): player's own team benefits
                (delta, player_on_away, -delta)
            }
        }
    };

    let (beneficiary_team, affected_team, anchor_prob, book, ws_age_ms, kalshi_mid) =
        if beneficiary_is_away {
            (
                away_team,
                home_team,
                away_anchor_prob,
                away_book,
                away_ws_age_ms,
                kalshi_away_mid,
            )
        } else {
            (
                home_team,
                away_team,
                1.0 - away_anchor_prob,
                home_book,
                home_ws_age_ms,
                kalshi_home_mid,
            )
        };

    let effective_logit_shift = (event.out_logit_shift * mag_delta).clamp(0.0, 0.85);
    let theoretical_fair_prob = sigmoid(logit(anchor_prob) + effective_logit_shift);

    let best_bid = book.best_bid();
    let best_ask = book.best_ask();
    let v2_fee_at_ask =
        best_ask.map(|a| polymarket_v2_taker_fee_per_share(a, 0.05, 1.0));
    let fee_ref = v2_fee_at_ask
        .unwrap_or_else(|| polymarket_v2_taker_fee_per_share(theoretical_fair_prob, 0.05, 1.0));
    let max_buy_price_ceiling =
        (theoretical_fair_prob - fee_ref - min_net_edge_prob).clamp(0.01, 0.99);

    if mag_delta < 0.05 {
        return Some(InjuryRepricingDecision {
            execution_mode: EXECUTION_MODE.to_owned(),
            beneficiary_team: beneficiary_team.to_owned(),
            affected_team: affected_team.to_owned(),
            anchor_prob_beneficiary: anchor_prob,
            prior_absence_weight: prev_w,
            delta_absence_weight: delta_absence,
            effective_logit_shift: 0.0,
            theoretical_fair_prob: anchor_prob,
            poly_best_bid: best_bid,
            poly_best_ask: best_ask,
            poly_ws_age_ms: ws_age_ms,
            poly_v2_fee_at_ask: v2_fee_at_ask,
            max_buy_price_ceiling,
            kalshi_beneficiary_mid: kalshi_mid,
            net_edge_bps_at_best_ask: None,
            fillable_usd_under_ceiling: 0.0,
            vwap_under_ceiling: None,
            verdict: ShadowSnipeVerdict::InsufficientEdgeOrDepth,
            reason: "duplicate_or_unchanged_player_status".to_owned(),
        });
    }

    if !book.has_valid_two_sided_book() {
        return Some(InjuryRepricingDecision {
            execution_mode: EXECUTION_MODE.to_owned(),
            beneficiary_team: beneficiary_team.to_owned(),
            affected_team: affected_team.to_owned(),
            anchor_prob_beneficiary: anchor_prob,
            prior_absence_weight: prev_w,
            delta_absence_weight: delta_absence,
            effective_logit_shift,
            theoretical_fair_prob,
            poly_best_bid: best_bid,
            poly_best_ask: best_ask,
            poly_ws_age_ms: ws_age_ms,
            poly_v2_fee_at_ask: v2_fee_at_ask,
            max_buy_price_ceiling,
            kalshi_beneficiary_mid: kalshi_mid,
            net_edge_bps_at_best_ask: None,
            fillable_usd_under_ceiling: 0.0,
            vwap_under_ceiling: None,
            verdict: ShadowSnipeVerdict::InsufficientEdgeOrDepth,
            reason: "invalid_or_one_sided_polymarket_book".to_owned(),
        });
    }

    let ws_fresh = ws_age_ms.is_some_and(|age| age >= 0 && age <= max_poly_ws_age_ms);
    if !ws_fresh {
        return Some(InjuryRepricingDecision {
            execution_mode: EXECUTION_MODE.to_owned(),
            beneficiary_team: beneficiary_team.to_owned(),
            affected_team: affected_team.to_owned(),
            anchor_prob_beneficiary: anchor_prob,
            prior_absence_weight: prev_w,
            delta_absence_weight: delta_absence,
            effective_logit_shift,
            theoretical_fair_prob,
            poly_best_bid: best_bid,
            poly_best_ask: best_ask,
            poly_ws_age_ms: ws_age_ms,
            poly_v2_fee_at_ask: v2_fee_at_ask,
            max_buy_price_ceiling,
            kalshi_beneficiary_mid: kalshi_mid,
            net_edge_bps_at_best_ask: None,
            fillable_usd_under_ceiling: 0.0,
            vwap_under_ceiling: None,
            verdict: ShadowSnipeVerdict::InsufficientEdgeOrDepth,
            reason: "stale_or_unconfirmed_polymarket_ws_book".to_owned(),
        });
    }

    // Sweep Polymarket L2 ask levels strictly <= max_buy_price_ceiling
    let mut fillable_usd = 0.0;
    let mut total_shares = 0.0;
    for lvl in &book.asks {
        let lvl_fee = polymarket_v2_taker_fee_per_share(lvl.price, 0.05, 1.0);
        if lvl.price + lvl_fee + min_net_edge_prob <= theoretical_fair_prob {
            fillable_usd += lvl.price * lvl.size_shares;
            total_shares += lvl.size_shares;
        } else {
            break;
        }
    }
    let vwap_under_ceiling = (total_shares > 0.0).then_some(fillable_usd / total_shares);

    let net_edge_bps_at_best_ask = best_ask.map(|ask| {
        let fee = polymarket_v2_taker_fee_per_share(ask, 0.05, 1.0);
        (theoretical_fair_prob - ask - fee) * 10_000.0
    });

    let (verdict, reason) = match (best_ask, net_edge_bps_at_best_ask) {
        (None, _) => (
            ShadowSnipeVerdict::InsufficientEdgeOrDepth,
            "missing_polymarket_ask_book".to_owned(),
        ),
        (Some(ask), Some(net_bps)) => {
            if ask > theoretical_fair_prob - fee_ref
                || kalshi_mid.is_some_and(|km| ask > km + 0.010 && ask > max_buy_price_ceiling)
            {
                (
                    ShadowSnipeVerdict::OvershootBlocked,
                    format!(
                        "ask={ask:.3} exceeds rapm_ceiling={max_buy_price_ceiling:.3} (fair={theoretical_fair_prob:.3})"
                    ),
                )
            } else if net_bps >= min_net_edge_prob * 10_000.0 && fillable_usd >= min_fillable_usd {
                (
                    ShadowSnipeVerdict::ActionableShadowSnipe,
                    format!(
                        "net_edge={net_bps:+.0}bps fillable=${fillable_usd:.0} under ceiling={max_buy_price_ceiling:.3}"
                    ),
                )
            } else {
                (
                    ShadowSnipeVerdict::InsufficientEdgeOrDepth,
                    format!(
                        "net_edge={net_bps:+.0}bps fillable=${fillable_usd:.0} below hurdle"
                    ),
                )
            }
        }
        _ => (
            ShadowSnipeVerdict::InsufficientEdgeOrDepth,
            "incomplete_quote".to_owned(),
        ),
    };

    Some(InjuryRepricingDecision {
        execution_mode: EXECUTION_MODE.to_owned(),
        beneficiary_team: beneficiary_team.to_owned(),
        affected_team: affected_team.to_owned(),
        anchor_prob_beneficiary: anchor_prob,
        prior_absence_weight: prev_w,
        delta_absence_weight: delta_absence,
        effective_logit_shift,
        theoretical_fair_prob,
        poly_best_bid: best_bid,
        poly_best_ask: best_ask,
        poly_ws_age_ms: ws_age_ms,
        poly_v2_fee_at_ask: v2_fee_at_ask,
        max_buy_price_ceiling,
        kalshi_beneficiary_mid: kalshi_mid,
        net_edge_bps_at_best_ask,
        fillable_usd_under_ceiling: fillable_usd,
        vwap_under_ceiling,
        verdict,
        reason,
    })
}

/// Validates an allowlisted HTTPS URL for Bluesky or X API requests.
fn validate_allowlisted_url(raw: &str, allowed_hosts: &[&str], expected_scheme: &str) -> Result<Url> {
    let url = Url::parse(raw).with_context(|| format!("invalid URL: {raw}"))?;
    if url.scheme() != expected_scheme {
        bail!("URL must use {expected_scheme}: {raw}");
    }
    let host = url.host_str().unwrap_or_default();
    if !allowed_hosts.contains(&host) {
        bail!("Host '{host}' is not allowlisted for {expected_scheme} client");
    }
    Ok(url)
}

/// Resolves Bluesky handles (e.g. `shamsbot.bsky.social`) or passthrough `did:plc:...` IDs.
pub async fn resolve_bluesky_handles(handles: &[String]) -> Result<Vec<(String, String)>> {
    let http = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .user_agent("monday-hft-collector/0.2.0 (readonly-nba-shock-shadow)")
        .build()
        .context("failed to build Bluesky handle resolver client")?;

    let mut resolved = Vec::new();
    for raw in handles {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("did:") {
            resolved.push((trimmed.to_owned(), trimmed.to_owned()));
            continue;
        }
        let encoded = urlencoding::encode(trimmed);
        let raw_url = format!(
            "https://public.api.bsky.app/xrpc/com.atproto.identity.resolveHandle?handle={encoded}"
        );
        let url = validate_allowlisted_url(&raw_url, ALLOWED_BLUESKY_API_HOSTS, "https")?;
        let resp = match http.get(url).send().await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(handle = trimmed, error = %err, "Bluesky handle resolution failed");
                continue;
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(
                handle = trimmed,
                status = %resp.status(),
                "Bluesky handle resolution returned non-200"
            );
            continue;
        }
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(handle = trimmed, error = %err, "Invalid Bluesky resolveHandle JSON");
                continue;
            }
        };
        if let Some(did) = val.get("did").and_then(Value::as_str) {
            resolved.push((trimmed.to_owned(), did.to_owned()));
        }
    }
    if resolved.is_empty() {
        bail!("Failed to resolve any Bluesky handle/DID from {handles:?}");
    }
    Ok(resolved)
}

/// Parses one raw Bluesky Jetstream WebSocket JSON message into an `IncomingSocialPost`.
pub fn parse_jetstream_message(
    raw_json: &str,
    handle_by_did: &HashMap<String, String>,
    received_utc_ms: i64,
) -> Option<(Option<i64>, Option<IncomingSocialPost>)> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    let time_us = val.get("time_us").and_then(Value::as_i64);
    if val.get("kind").and_then(Value::as_str) != Some("commit") {
        return Some((time_us, None));
    }
    let commit = val.get("commit")?;
    if commit.get("operation").and_then(Value::as_str) != Some("create")
        || commit.get("collection").and_then(Value::as_str) != Some("app.bsky.feed.post")
    {
        return Some((time_us, None));
    }
    let did = val.get("did").and_then(Value::as_str)?;
    let rkey = commit.get("rkey").and_then(Value::as_str).unwrap_or("unknown");
    let record = commit.get("record")?;
    let text = record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let created_utc_ms = record
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .or_else(|| time_us.map(|us| us / 1_000))
        .unwrap_or(received_utc_ms);

    let mut image_alts = Vec::new();
    if let Some(images) = record
        .pointer("/embed/images")
        .and_then(Value::as_array)
    {
        for img in images {
            if let Some(alt) = img.get("alt").and_then(Value::as_str) {
                if !alt.trim().is_empty() {
                    image_alts.push(alt.to_owned());
                }
            }
        }
    }
    if text.trim().is_empty() && image_alts.is_empty() {
        return Some((time_us, None));
    }
    let author_handle = handle_by_did
        .get(did)
        .cloned()
        .unwrap_or_else(|| did.to_owned());

    Some((
        time_us,
        Some(IncomingSocialPost {
            source_kind: SocialSourceKind::BlueskyJetstream,
            author_handle,
            post_id: format!("at://{did}/app.bsky.feed.post/{rkey}"),
            created_utc_ms,
            received_utc_ms,
            text,
            image_alts,
        }),
    ))
}

/// Parses one NDJSON line from the X API v2 Filtered Stream into an `IncomingSocialPost`.
pub fn parse_x_filtered_stream_line(
    raw_line: &str,
    received_utc_ms: i64,
) -> Option<IncomingSocialPost> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let data = val.get("data")?;
    let id = data.get("id").and_then(Value::as_str)?;
    let text = data.get("text").and_then(Value::as_str)?.to_owned();
    let author_id = data.get("author_id").and_then(Value::as_str).unwrap_or("");
    let author_handle = val
        .pointer("/includes/users")
        .and_then(Value::as_array)
        .and_then(|users| {
            users.iter().find_map(|u| {
                let uid = u.get("id").and_then(Value::as_str)?;
                if uid == author_id {
                    u.get("username").and_then(Value::as_str).map(|s| format!("@{s}"))
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| {
            if author_id.is_empty() {
                "x_stream".to_owned()
            } else {
                format!("x:{author_id}")
            }
        });
    let created_utc_ms = data
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(received_utc_ms);

    Some(IncomingSocialPost {
        source_kind: SocialSourceKind::XFilteredStream,
        author_handle,
        post_id: format!("x:{id}"),
        created_utc_ms,
        received_utc_ms,
        text,
        image_alts: Vec::new(),
    })
}

/// Shared liveness counters for the social stream tasks.
#[derive(Debug, Default)]
pub struct SocialStreamTelemetry {
    pub bluesky_connected: AtomicBool,
    pub bluesky_posts_total: AtomicU64,
    pub bluesky_reconnects_total: AtomicU64,
    pub x_stream_connected: AtomicBool,
    pub x_posts_total: AtomicU64,
    pub x_reconnects_total: AtomicU64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "Live WebSocket/SSE ingestion boundary stamps received_utc_ms on incoming network frames"
)]
fn network_boundary_now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Spawns the live Bluesky Jetstream WebSocket listener with automatic cursor-resuming reconnect.
pub fn spawn_bluesky_jetstream_task(
    resolved_handles: Vec<(String, String)>,
    tx: mpsc::Sender<IncomingSocialPost>,
    telemetry: Arc<SocialStreamTelemetry>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut handle_by_did = HashMap::new();
        let mut dids = Vec::new();
        for (handle, did) in resolved_handles {
            handle_by_did.insert(did.clone(), handle);
            dids.push(did);
        }

        let mut last_cursor_us: Option<i64> = None;
        let mut backoff_secs = 2u64;

        loop {
            let mut query = String::from("wantedCollections=app.bsky.feed.post");
            for did in &dids {
                query.push_str("&wantedDids=");
                query.push_str(&urlencoding::encode(did));
            }
            if let Some(cur) = last_cursor_us {
                query.push_str(&format!("&cursor={cur}"));
            }
            let raw_url = format!("wss://{DEFAULT_JETSTREAM_HOST}/subscribe?{query}");
            let validated = match validate_allowlisted_url(&raw_url, ALLOWED_JETSTREAM_HOSTS, "wss")
            {
                Ok(u) => u,
                Err(err) => {
                    tracing::error!(error = %err, "Invalid Bluesky Jetstream URL");
                    break;
                }
            };

            match connect_async(validated.as_str()).await {
                Ok((ws_stream, _)) => {
                    telemetry.bluesky_connected.store(true, Ordering::Relaxed);
                    backoff_secs = 2;
                    let (_write, mut read) = ws_stream.split();
                    while let Some(frame_res) = read.next().await {
                        match frame_res {
                            Ok(Message::Text(txt)) => {
                                let rx_ms = network_boundary_now_ms();
                                if let Some((ts_us, post_opt)) =
                                    parse_jetstream_message(&txt, &handle_by_did, rx_ms)
                                {
                                    if let Some(us) = ts_us {
                                        last_cursor_us = Some(us);
                                    }
                                    if let Some(post) = post_opt {
                                        telemetry
                                            .bluesky_posts_total
                                            .fetch_add(1, Ordering::Relaxed);
                                        if tx.send(post).await.is_err() {
                                            telemetry
                                                .bluesky_connected
                                                .store(false, Ordering::Relaxed);
                                            return;
                                        }
                                    }
                                }
                            }
                            Ok(Message::Close(_)) => break,
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(error = %err, "Bluesky Jetstream WS frame error");
                                break;
                            }
                        }
                    }
                    telemetry.bluesky_connected.store(false, Ordering::Relaxed);
                }
                Err(err) => {
                    telemetry.bluesky_connected.store(false, Ordering::Relaxed);
                    tracing::warn!(error = %err, "Bluesky Jetstream WS connect failed");
                }
            }

            telemetry
                .bluesky_reconnects_total
                .fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            backoff_secs = (backoff_secs * 2).min(60);
        }
    })
}

/// Spawns the optional X API v2 Filtered Stream HTTPS reader (only when a token file is configured).
/// The bearer token is never logged or persisted.
pub fn spawn_x_filtered_stream_task(
    bearer_token: String,
    tx: mpsc::Sender<IncomingSocialPost>,
    telemetry: Arc<SocialStreamTelemetry>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let http = match Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .user_agent("monday-hft-collector/0.2.0 (readonly-nba-shock-shadow)")
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "Failed to build X Filtered Stream HTTP client");
                return;
            }
        };

        let raw_url = "https://api.x.com/2/tweets/search/stream?tweet.fields=created_at,author_id&expansions=author_id&user.fields=username";
        let url = match validate_allowlisted_url(raw_url, ALLOWED_X_API_HOSTS, "https") {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(error = %err, "Invalid X Filtered Stream URL");
                return;
            }
        };

        let mut backoff_secs = 5u64;
        loop {
            match http
                .get(url.clone())
                .bearer_auth(&bearer_token)
                .send()
                .await
            {
                Ok(mut resp) if resp.status().is_success() => {
                    telemetry.x_stream_connected.store(true, Ordering::Relaxed);
                    backoff_secs = 5;
                    let mut buf = Vec::<u8>::with_capacity(8_192);
                    loop {
                        match resp.chunk().await {
                            Ok(Some(bytes)) => {
                                buf.extend_from_slice(&bytes);
                                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                                    let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                                    let line_str = String::from_utf8_lossy(&line_bytes);
                                    let rx_ms = network_boundary_now_ms();
                                    if let Some(post) =
                                        parse_x_filtered_stream_line(&line_str, rx_ms)
                                    {
                                        telemetry.x_posts_total.fetch_add(1, Ordering::Relaxed);
                                        if tx.send(post).await.is_err() {
                                            telemetry
                                                .x_stream_connected
                                                .store(false, Ordering::Relaxed);
                                            return;
                                        }
                                    }
                                }
                                if buf.len() > 262_144 {
                                    buf.clear();
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                tracing::warn!(error = %err, "X Filtered Stream read error");
                                break;
                            }
                        }
                    }
                    telemetry.x_stream_connected.store(false, Ordering::Relaxed);
                }
                Ok(resp) => {
                    telemetry.x_stream_connected.store(false, Ordering::Relaxed);
                    tracing::warn!(
                        status = %resp.status(),
                        "X Filtered Stream returned non-200 (token redacted)"
                    );
                }
                Err(err) => {
                    telemetry.x_stream_connected.store(false, Ordering::Relaxed);
                    tracing::warn!(error = %err, "X Filtered Stream connect failed");
                }
            }

            telemetry.x_reconnects_total.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            backoff_secs = (backoff_secs * 2).min(120);
        }
    })
}
