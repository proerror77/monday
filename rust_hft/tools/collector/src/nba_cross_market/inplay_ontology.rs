//! Strict-PIT NBA In-Play Dead-Ball Subgraph Extractor & `MondayV3 3.8.0` `EventCheckpointSpec` Builder.
//!
//! Extracts strictly Q1-Q3 (`1 <= period <= 3`) player rotation rest, 4+ personal foul trouble,
//! and star-disappearance/injury shock flags from ESPN Play-by-Play summaries, combines them with
//! strictly prior-day (`prior_date < date_iso`) Team PIT Q4 net-margin & B2B fatigue profiles,
//! and formats `EventCheckpointSpec` payloads for `MondayV3 3.8.0` Ontology reasoning.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::l2_inplay_tape::is_verified_scheduled_intermission;
use super::market_data::EspnGameAnchor;
use super::spec::{normalize_espn_team_abbr, ClockSafetyWindow};

const Q4_MARGIN_PRIOR_GAMES: f64 = 8.0;

const EXCLUDED_FOUL_KEYWORDS: &[&str] = &[
    "technical",
    "delay of game",
    "defensive 3-seconds",
    "defensive 3 seconds",
    "ejection",
    "double technical",
];

const INJURY_OR_EJECTION_KEYWORDS: &[&str] = &[
    "ejected",
    "ejection",
    "flagrant foul type 2",
    "locker room",
    "injured",
    "will not return",
];

/// Strictly prior-day (`prior_date < date_iso`) team Q4 performance and schedule-fatigue prior.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamPitQ4Prior {
    pub prior_games: u32,
    pub q4_margin_shrunk: f64,
    pub is_b2b: bool,
}

/// Strictly Q1-Q3 (`period <= 3`) player rotation, foul-trouble, and shock subgraph extracted
/// from ESPN Play-by-Play events (zero post-game boxscore totals).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InPlayPlayerSubgraph {
    pub q1_q3_play_count: usize,
    pub max_period_seen: u32,
    pub q3_end_confirmed: bool,
    pub q4_play_resumed: bool,
    pub away_score: i32,
    pub home_score: i32,
    pub score_diff: i32,
    pub away_tactical_late_q3_rest: i32,
    pub home_tactical_late_q3_rest: i32,
    pub away_top3_foul_4plus: i32,
    pub home_top3_foul_4plus: i32,
    pub away_star_shock: i32,
    pub home_star_shock: i32,
}

/// Serializable `MondayV3 3.8.0` `EventCheckpointSpec` payload persisted in `GameScanReport`
/// and projected onto `Underlying.eventCheckpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventCheckpointPayload {
    pub domain_archetype: String,
    pub lifecycle_stage: String,
    pub window_regime: String,
    pub checkpoint_code: String,
    pub invalidation_shock: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shock_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_context_json: Option<String>,
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_at: Option<String>,
}

/// Ontology-adjudicated dead-ball decision returned after `EvaluateSportsInPlayReversal` ->
/// `RecordOpportunityTriage` -> `ValidatePredictionOpportunityTriage` inside `MondayV3 3.8.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OntologyAdjudicatedInPlayDecision {
    pub opportunity_id: String,
    pub underlying_id: String,
    pub poly_slug: String,
    pub outcome_team: String,
    pub token_id: String,
    pub maker_bid_quote: f64,
    pub recommended_usd: f64,
    pub posterior_prob: f64,
    pub market_anchor_prob: f64,
    pub net_maker_edge_bps: f64,
    pub recommended_execution_tier: String,
    pub cancel_before_live_resume: bool,
    pub validation_passed: bool,
    pub recommended_disposition: String,
    pub causal_summary: String,
}

/// Parses ESPN play clock (`"8:08"`, `"10.5"`, `"0.0"`) into seconds remaining in period.
pub fn parse_espn_play_clock_secs(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((mins_s, secs_s)) = s.split_once(':') {
        let mins: i64 = mins_s.parse().ok()?;
        let secs: f64 = secs_s.parse().ok()?;
        if mins < 0 || !secs.is_finite() || secs < 0.0 {
            return None;
        }
        return Some((mins as f64) * 60.0 + secs);
    }
    let val: f64 = s.parse().ok()?;
    (val.is_finite() && val >= 0.0).then_some(val)
}

/// Extracts `{1: q1, 2: q2, 3: q3, 4: q4}` integer points from ESPN competitor `linescores`.
pub fn parse_competitor_quarter_scores(linescores: Option<&Value>) -> HashMap<u32, i32> {
    let mut out = HashMap::new();
    let Some(arr) = linescores.and_then(Value::as_array) else {
        return out;
    };
    for item in arr {
        let Some(period) = item
            .get("period")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        else {
            continue;
        };
        let val_opt = item
            .get("value")
            .and_then(Value::as_f64)
            .or_else(|| {
                item.get("displayValue")
                    .and_then(Value::as_str)
                    .and_then(|s| s.trim().parse::<f64>().ok())
            })
            .filter(|v| v.is_finite());
        if let Some(v) = val_opt {
            out.insert(period, v.round() as i32);
        }
    }
    out
}

/// Accumulates strictly prior-day (`game_date < target_date`) completed ESPN scoreboard games
/// into empirical-Bayes shrinkage-smoothed Q4 net margins and B2B flags.
pub fn compute_pit_q4_priors_from_scoreboards(
    target_date_iso: &str,
    prior_scoreboards: &[(String, Value)],
) -> HashMap<String, TeamPitQ4Prior> {
    let Ok(target_date) = NaiveDate::parse_from_str(target_date_iso, "%Y-%m-%d") else {
        return HashMap::new();
    };
    let mut q4_sums: HashMap<String, i32> = HashMap::new();
    let mut q4_counts: HashMap<String, u32> = HashMap::new();
    let mut played_yesterday: HashSet<String> = HashSet::new();

    for (day_iso, sb_val) in prior_scoreboards {
        let Ok(day_date) = NaiveDate::parse_from_str(day_iso, "%Y-%m-%d") else {
            continue;
        };
        // Strict day-batch PIT: refuse same-day or future scoreboards!
        if day_date >= target_date {
            continue;
        }
        let is_yesterday = (target_date - day_date).num_days() == 1;
        let Some(events) = sb_val.get("events").and_then(Value::as_array) else {
            continue;
        };
        for ev in events {
            let season_type = ev.pointer("/season/type").and_then(Value::as_i64);
            if !matches!(season_type, Some(2 | 3)) {
                continue;
            }
            let Some(comp) = ev
                .get("competitions")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            else {
                continue;
            };
            let completed = comp
                .pointer("/status/type/completed")
                .or_else(|| ev.pointer("/status/type/completed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !completed {
                continue;
            }
            let Some(competitors) = comp.get("competitors").and_then(Value::as_array) else {
                continue;
            };
            let mut away_code = None;
            let mut home_code = None;
            let mut away_qs = HashMap::new();
            let mut home_qs = HashMap::new();
            for c in competitors {
                let Some(side) = c.get("homeAway").and_then(Value::as_str) else {
                    continue;
                };
                let Some(abbr) = c
                    .pointer("/team/abbreviation")
                    .and_then(Value::as_str)
                    .map(normalize_espn_team_abbr)
                else {
                    continue;
                };
                let qs = parse_competitor_quarter_scores(c.get("linescores"));
                if side == "away" {
                    away_code = Some(abbr);
                    away_qs = qs;
                } else if side == "home" {
                    home_code = Some(abbr);
                    home_qs = qs;
                }
            }
            let (Some(away), Some(home)) = (away_code, home_code) else {
                continue;
            };
            if is_yesterday {
                played_yesterday.insert(away.clone());
                played_yesterday.insert(home.clone());
            }
            if let (Some(&aq4), Some(&hq4)) = (away_qs.get(&4), home_qs.get(&4)) {
                let diff = aq4 - hq4;
                *q4_sums.entry(away.clone()).or_insert(0) += diff;
                *q4_counts.entry(away).or_insert(0) += 1;
                *q4_sums.entry(home.clone()).or_insert(0) -= diff;
                *q4_counts.entry(home).or_insert(0) += 1;
            }
        }
    }

    let mut all_teams: HashSet<String> = q4_counts.keys().cloned().collect();
    all_teams.extend(played_yesterday.iter().cloned());

    let mut out = HashMap::with_capacity(all_teams.len());
    for team in all_teams {
        let cnt = q4_counts.get(&team).copied().unwrap_or(0);
        let sum = q4_sums.get(&team).copied().unwrap_or(0);
        let shrunk =
            ((sum as f64) / ((cnt as f64) + Q4_MARGIN_PRIOR_GAMES) * 10_000.0).round() / 10_000.0;
        out.insert(
            team.clone(),
            TeamPitQ4Prior {
                prior_games: cnt,
                q4_margin_shrunk: shrunk,
                is_b2b: played_yesterday.contains(&team),
            },
        );
    }
    out
}

/// Verifies that every non-postponed/non-canceled regular-season or play-in game on all prior
/// scoreboards (`day_date < target_date`) has finalized (`completed == true`) with complete Q4
/// linescores. Prevents UTC-midnight rollover from caching incomplete B2B / Q4 priors while
/// yesterday's late-night games are still in progress.
pub fn all_prior_regular_season_games_finalized(
    target_date_iso: &str,
    prior_scoreboards: &[(String, Value)],
) -> bool {
    let Ok(target_date) = NaiveDate::parse_from_str(target_date_iso, "%Y-%m-%d") else {
        return false;
    };
    for (day_iso, sb_val) in prior_scoreboards {
        let Ok(day_date) = NaiveDate::parse_from_str(day_iso, "%Y-%m-%d") else {
            return false;
        };
        if day_date >= target_date {
            continue;
        }
        let Some(events) = sb_val.get("events").and_then(Value::as_array) else {
            return false;
        };
        for ev in events {
            let season_type = ev.pointer("/season/type").and_then(Value::as_i64);
            if !matches!(season_type, Some(2 | 3)) {
                continue;
            }
            let Some(comp) = ev
                .get("competitions")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            else {
                return false;
            };
            let status_name = comp
                .pointer("/status/type/name")
                .or_else(|| ev.pointer("/status/type/name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_uppercase();
            if status_name.contains("POSTPONED")
                || status_name.contains("CANCELED")
                || status_name.contains("CANCELLED")
            {
                continue;
            }
            let completed = comp
                .pointer("/status/type/completed")
                .or_else(|| ev.pointer("/status/type/completed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !completed {
                return false;
            }
            let Some(competitors) = comp.get("competitors").and_then(Value::as_array) else {
                return false;
            };
            let mut away_has_q4 = false;
            let mut home_has_q4 = false;
            for c in competitors {
                let Some(side) = c.get("homeAway").and_then(Value::as_str) else {
                    continue;
                };
                let qs = parse_competitor_quarter_scores(c.get("linescores"));
                if side == "away" && qs.contains_key(&4) {
                    away_has_q4 = true;
                } else if side == "home" && qs.contains_key(&4) {
                    home_has_q4 = true;
                }
            }
            if !away_has_q4 || !home_has_q4 {
                return false;
            }
        }
    }
    true
}

#[derive(Default)]
struct SidePlayTracker {
    next_seq: usize,
    first_seen_q1_q3: HashMap<String, usize>,
    first_seen_q1_q2: HashMap<String, usize>,
    fouls: HashMap<String, u32>,
    usage_q1_q3: HashMap<String, u32>,
    usage_q1_q2: HashMap<String, u32>,
    q3_appearances: HashMap<String, u32>,
    on_court_q3: HashMap<String, bool>,
    last_sub_out_q3: HashMap<String, (f64, i32)>,
    disqualified_or_shock: HashSet<String>,
}

impl SidePlayTracker {
    fn top_n_usage(
        map: &HashMap<String, u32>,
        first_seen: &HashMap<String, usize>,
        n: usize,
        min_usage: u32,
    ) -> Vec<String> {
        let mut pairs: Vec<(&String, &u32, usize)> = map
            .iter()
            .filter(|(_, &u)| u >= min_usage)
            .map(|(k, u)| (k, u, first_seen.get(k).copied().unwrap_or(usize::MAX)))
            .collect();
        pairs.sort_by(|a, b| {
            b.1.cmp(a.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.cmp(b.0))
        });
        pairs
            .into_iter()
            .take(n)
            .map(|(k, _, _)| k.clone())
            .collect()
    }

    fn summarize(&self, q3_abs_margin: i32, has_q3_plays: bool) -> (i32, i32, i32) {
        let top2 = Self::top_n_usage(&self.usage_q1_q3, &self.first_seen_q1_q3, 2, 1);
        let top2_h1 = Self::top_n_usage(&self.usage_q1_q2, &self.first_seen_q1_q2, 2, 300);
        let top3 = Self::top_n_usage(&self.usage_q1_q3, &self.first_seen_q1_q3, 3, 1);

        let mut union_stars: Vec<String> = top2.clone();
        for h in &top2_h1 {
            if !union_stars.contains(h) {
                union_stars.push(h.clone());
            }
        }

        let mut star_shock = 0i32;
        for ath in &union_stars {
            if self.disqualified_or_shock.contains(ath) {
                star_shock += 1;
                continue;
            }
            if has_q3_plays
                && top2_h1.contains(ath)
                && self.q3_appearances.get(ath).copied().unwrap_or(0) == 0
                && q3_abs_margin <= 18
            {
                star_shock += 1;
                continue;
            }
            if let Some(&(sub_clock, _)) = self.last_sub_out_q3.get(ath) {
                if has_q3_plays
                    && top2_h1.contains(ath)
                    && self.on_court_q3.get(ath) == Some(&false)
                    && sub_clock > 330.0
                    && self.fouls.get(ath).copied().unwrap_or(0) <= 3
                    && q3_abs_margin <= 16
                {
                    star_shock += 1;
                }
            }
        }

        let mut tactical_rest = 0i32;
        if has_q3_plays {
            for ath in &top2 {
                if self.disqualified_or_shock.contains(ath) {
                    continue;
                }
                if let Some(&(sub_clock, sub_abs_diff)) = self.last_sub_out_q3.get(ath) {
                    if self.q3_appearances.get(ath).copied().unwrap_or(0) >= 2
                        && self.on_court_q3.get(ath) == Some(&false)
                        && (15.0..=240.0).contains(&sub_clock)
                        && sub_abs_diff <= 14
                        && q3_abs_margin <= 14
                        && self.fouls.get(ath).copied().unwrap_or(0) <= 3
                    {
                        tactical_rest += 1;
                    }
                }
            }
        }

        let top3_foul_4plus = top3
            .iter()
            .filter(|ath| self.fouls.get(*ath).copied().unwrap_or(0) >= 4)
            .count() as i32;

        (tactical_rest, top3_foul_4plus, star_shock)
    }
}

/// Extracts strictly Q1-Q3 (`1 <= period <= 3`) player rotation, foul trouble, and shock flags
/// from an ESPN `summary` JSON payload. Never reads `boxscore.players` totals.
pub fn extract_inplay_player_subgraph(
    summary_json: &Value,
    away_team: &str,
    home_team: &str,
) -> Option<InPlayPlayerSubgraph> {
    let box_teams = summary_json.pointer("/boxscore/teams")?.as_array()?;
    let mut away_tid = None;
    let mut home_tid = None;
    for entry in box_teams {
        let tid = entry
            .pointer("/team/id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let abbr = entry
            .pointer("/team/abbreviation")
            .and_then(Value::as_str)
            .map(normalize_espn_team_abbr)?;
        if abbr == away_team {
            away_tid = Some(tid.to_owned());
        } else if abbr == home_team {
            home_tid = Some(tid.to_owned());
        }
    }
    let (away_tid, home_tid) = (away_tid?, home_tid?);

    let plays = summary_json.get("plays")?.as_array()?;
    let mut away_tr = SidePlayTracker::default();
    let mut home_tr = SidePlayTracker::default();
    let mut q1_q3_play_count = 0usize;
    let mut max_period_seen = 0u32;
    let mut q3_end_confirmed = false;
    let mut q4_play_resumed = false;
    let mut last_away_score = None;
    let mut last_home_score = None;

    for play in plays {
        let Some(period_num) = play
            .pointer("/period/number")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        else {
            continue;
        };
        if period_num >= 4 {
            q3_end_confirmed = true;
            q4_play_resumed = true;
            continue;
        }
        if !(1..=3).contains(&period_num) {
            continue;
        }
        q1_q3_play_count += 1;
        max_period_seen = max_period_seen.max(period_num);

        if let (Some(a_sc), Some(h_sc)) = (
            play.get("awayScore")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
            play.get("homeScore")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
        ) {
            last_away_score = Some(a_sc);
            last_home_score = Some(h_sc);
        }
        let cur_abs_diff = match (last_away_score, last_home_score) {
            (Some(a), Some(h)) => (a - h).abs(),
            _ => 0,
        };

        let clock_secs =
            parse_espn_play_clock_secs(play.pointer("/clock/displayValue").and_then(Value::as_str));
        let type_low = play
            .pointer("/type/text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let text_low = play
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if period_num == 3
            && (clock_secs == Some(0.0)
                || type_low.contains("end period")
                || type_low.contains("end of period")
                || text_low.contains("end of the 3rd quarter")
                || text_low.contains("end of 3rd quarter"))
        {
            q3_end_confirmed = true;
        }

        let Some(tid) = play
            .pointer("/team/id")
            .and_then(Value::as_str)
            .map(str::trim)
        else {
            continue;
        };
        let tr = if tid == away_tid {
            &mut away_tr
        } else if tid == home_tid {
            &mut home_tr
        } else {
            continue;
        };

        let mut ath_ids = Vec::new();
        if let Some(parts) = play.get("participants").and_then(Value::as_array) {
            for p in parts {
                if let Some(aid) = p
                    .pointer("/athlete/id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ath_ids.push(aid.to_owned());
                } else if let Some(aid_num) = p.pointer("/athlete/id").and_then(Value::as_i64) {
                    ath_ids.push(aid_num.to_string());
                }
            }
        }
        let primary_ath = ath_ids.first().cloned();
        let scoring = play
            .get("scoringPlay")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let shooting = play
            .get("shootingPlay")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pts_att = play.get("pointsAttempted").and_then(Value::as_i64);

        if period_num == 3 && type_low.contains("substitution") {
            if let Some(entering) = ath_ids.first() {
                tr.on_court_q3.insert(entering.clone(), true);
                *tr.q3_appearances.entry(entering.clone()).or_insert(0) += 1;
            }
            if let Some(exiting) = ath_ids.get(1) {
                tr.on_court_q3.insert(exiting.clone(), false);
                *tr.q3_appearances.entry(exiting.clone()).or_insert(0) += 1;
                if let Some(clk) = clock_secs {
                    tr.last_sub_out_q3
                        .insert(exiting.clone(), (clk, cur_abs_diff));
                }
            }
            continue;
        }

        if period_num == 3 {
            if let Some(ref p_ath) = primary_ath {
                *tr.q3_appearances.entry(p_ath.clone()).or_insert(0) += 1;
                if tr.on_court_q3.get(p_ath) != Some(&false) {
                    tr.on_court_q3.insert(p_ath.clone(), true);
                }
            }
        }

        if INJURY_OR_EJECTION_KEYWORDS
            .iter()
            .any(|kw| text_low.contains(kw) || type_low.contains(kw))
        {
            if let Some(ref p_ath) = primary_ath {
                tr.disqualified_or_shock.insert(p_ath.clone());
            }
        }

        let mut add_usage = |ath_opt: Option<&String>, pts: u32| {
            if let Some(ath) = ath_opt {
                if !tr.first_seen_q1_q3.contains_key(ath) {
                    let seq = tr.next_seq;
                    tr.next_seq += 1;
                    tr.first_seen_q1_q3.insert(ath.clone(), seq);
                }
                *tr.usage_q1_q3.entry(ath.clone()).or_insert(0) += pts;
                if period_num <= 2 {
                    if !tr.first_seen_q1_q2.contains_key(ath) {
                        let seq = tr.next_seq;
                        tr.next_seq += 1;
                        tr.first_seen_q1_q2.insert(ath.clone(), seq);
                    }
                    *tr.usage_q1_q2.entry(ath.clone()).or_insert(0) += pts;
                }
            }
        };

        if shooting {
            match pts_att {
                Some(2 | 3) => {
                    add_usage(primary_ath.as_ref(), 100);
                    if scoring {
                        if let Some(assister) = ath_ids.get(1) {
                            if period_num == 3 {
                                *tr.q3_appearances.entry(assister.clone()).or_insert(0) += 1;
                                if tr.on_court_q3.get(assister) != Some(&false) {
                                    tr.on_court_q3.insert(assister.clone(), true);
                                }
                            }
                            add_usage(Some(assister), 35);
                        }
                    }
                }
                Some(1) => {
                    add_usage(primary_ath.as_ref(), 44);
                }
                _ => {}
            }
        }
        if type_low.contains("turnover") {
            add_usage(primary_ath.as_ref(), 100);
        }
        if type_low.contains("foul")
            && !EXCLUDED_FOUL_KEYWORDS
                .iter()
                .any(|kw| type_low.contains(kw))
        {
            if let Some(ref p_ath) = primary_ath {
                let cnt = tr.fouls.entry(p_ath.clone()).or_insert(0);
                *cnt += 1;
                if *cnt >= 6 {
                    tr.disqualified_or_shock.insert(p_ath.clone());
                }
            }
        }
    }

    if q1_q3_play_count < 30 {
        return None;
    }
    let (away_score, home_score) = (last_away_score?, last_home_score?);
    let score_diff = away_score - home_score;
    let abs_margin = score_diff.abs();
    let has_q3_plays = max_period_seen >= 3;

    let (away_rest, away_foul4, away_shock) = away_tr.summarize(abs_margin, has_q3_plays);
    let (home_rest, home_foul4, home_shock) = home_tr.summarize(abs_margin, has_q3_plays);

    Some(InPlayPlayerSubgraph {
        q1_q3_play_count,
        max_period_seen,
        q3_end_confirmed,
        q4_play_resumed,
        away_score,
        home_score,
        score_diff,
        away_tactical_late_q3_rest: away_rest,
        home_tactical_late_q3_rest: home_rest,
        away_top3_foul_4plus: away_foul4,
        home_top3_foul_4plus: home_foul4,
        away_star_shock: away_shock,
        home_star_shock: home_shock,
    })
}

/// Input parameters for constructing an aligned NBA `MondayV3 3.8.0` `EventCheckpointSpec`.
pub struct BuildEventCheckpointInput<'a> {
    pub away_team: &'a str,
    pub home_team: &'a str,
    pub clock_window: ClockSafetyWindow,
    pub poly_venue_settled: bool,
    pub espn: Option<&'a EspnGameAnchor>,
    pub inplay_subgraph: Option<&'a InPlayPlayerSubgraph>,
    pub pit_priors_verified: bool,
    pub away_prior: Option<&'a TeamPitQ4Prior>,
    pub home_prior: Option<&'a TeamPitQ4Prior>,
    pub observed_iso: &'a str,
}

/// Builds the canonical `MondayV3 3.8.0` `EventCheckpointSpec` payload for an aligned NBA game.
pub fn build_event_checkpoint_for_game(
    input: &BuildEventCheckpointInput<'_>,
) -> EventCheckpointPayload {
    let BuildEventCheckpointInput {
        away_team,
        home_team,
        clock_window,
        poly_venue_settled,
        espn,
        inplay_subgraph,
        pit_priors_verified,
        away_prior,
        home_prior,
        observed_iso,
    } = *input;
    if poly_venue_settled || clock_window == ClockSafetyWindow::PostGame {
        return EventCheckpointPayload {
            domain_archetype: "sports_inplay".to_owned(),
            lifecycle_stage: "settled".to_owned(),
            window_regime: "frozen".to_owned(),
            checkpoint_code: "POST_GAME".to_owned(),
            invalidation_shock: false,
            shock_summary: None,
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    }

    if clock_window == ClockSafetyWindow::PreGameSafe {
        return EventCheckpointPayload {
            domain_archetype: "pre_event_parity".to_owned(),
            lifecycle_stage: "pre_event".to_owned(),
            window_regime: "quiescent_safe".to_owned(),
            checkpoint_code: "PRE_TIPOFF".to_owned(),
            invalidation_shock: false,
            shock_summary: None,
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    }

    if clock_window == ClockSafetyWindow::TipoffFreeze {
        return EventCheckpointPayload {
            domain_archetype: "sports_inplay".to_owned(),
            lifecycle_stage: "late_freeze".to_owned(),
            window_regime: "frozen".to_owned(),
            checkpoint_code: "TIPOFF_FREEZE".to_owned(),
            invalidation_shock: false,
            shock_summary: None,
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    }

    let Some(anchor) = espn else {
        return EventCheckpointPayload {
            domain_archetype: "sports_inplay".to_owned(),
            lifecycle_stage: "late_freeze".to_owned(),
            window_regime: "frozen".to_owned(),
            checkpoint_code: "UNKNOWN_ESPN_CLOCK".to_owned(),
            invalidation_shock: true,
            shock_summary: Some("missing_espn_anchor".to_owned()),
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    };

    let is_intermission = anchor
        .live_status
        .as_ref()
        .is_some_and(is_verified_scheduled_intermission);

    if !is_intermission {
        return EventCheckpointPayload {
            domain_archetype: "sports_inplay".to_owned(),
            lifecycle_stage: "in_progress_active".to_owned(),
            window_regime: "live_latency_exposed".to_owned(),
            checkpoint_code: "LIVE_RUNNING_CLOCK".to_owned(),
            invalidation_shock: false,
            shock_summary: None,
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    }

    let live = anchor.live_status.as_ref();
    let period = live.and_then(|l| l.period).unwrap_or(0);
    let cp_code = match period {
        1 => "END_Q1",
        2 => "HALFTIME",
        3 => "END_Q3",
        _ => "INTERMISSION",
    };

    // Only END_Q3 with a verified Q1-Q3 PBP subgraph unlocks quiescent_safe sports_inplay reasoning;
    // if PBP subgraph is missing or lags behind END_Q3 scoreboard scores, fail closed (`window_regime = "frozen"`).
    let Some(sub) = inplay_subgraph else {
        return EventCheckpointPayload {
            domain_archetype: "sports_inplay".to_owned(),
            lifecycle_stage: "quiescent_intermission".to_owned(),
            window_regime: "frozen".to_owned(),
            checkpoint_code: cp_code.to_owned(),
            invalidation_shock: true,
            shock_summary: Some("missing_verified_pbp_subgraph".to_owned()),
            domain_context_json: None,
            observed_at: observed_iso.to_owned(),
            known_at: Some(observed_iso.to_owned()),
        };
    };

    if period == 3 {
        if sub.q4_play_resumed {
            return EventCheckpointPayload {
                domain_archetype: "sports_inplay".to_owned(),
                lifecycle_stage: "in_progress_active".to_owned(),
                window_regime: "live_latency_exposed".to_owned(),
                checkpoint_code: "LIVE_RUNNING_CLOCK".to_owned(),
                invalidation_shock: true,
                shock_summary: Some("q4_already_resumed_in_summary_pbp".to_owned()),
                domain_context_json: None,
                observed_at: observed_iso.to_owned(),
                known_at: Some(observed_iso.to_owned()),
            };
        }
        if !pit_priors_verified {
            return EventCheckpointPayload {
                domain_archetype: "sports_inplay".to_owned(),
                lifecycle_stage: "quiescent_intermission".to_owned(),
                window_regime: "frozen".to_owned(),
                checkpoint_code: cp_code.to_owned(),
                invalidation_shock: true,
                shock_summary: Some("unverified_historical_team_pit_priors".to_owned()),
                domain_context_json: None,
                observed_at: observed_iso.to_owned(),
                known_at: Some(observed_iso.to_owned()),
            };
        }
        let scores_match = live.and_then(|l| l.away_score) == Some(sub.away_score)
            && live.and_then(|l| l.home_score) == Some(sub.home_score);
        if !sub.q3_end_confirmed || sub.max_period_seen < 3 || !scores_match {
            return EventCheckpointPayload {
                domain_archetype: "sports_inplay".to_owned(),
                lifecycle_stage: "quiescent_intermission".to_owned(),
                window_regime: "frozen".to_owned(),
                checkpoint_code: cp_code.to_owned(),
                invalidation_shock: true,
                shock_summary: Some("incomplete_or_mismatched_q3_pbp".to_owned()),
                domain_context_json: None,
                observed_at: observed_iso.to_owned(),
                known_at: Some(observed_iso.to_owned()),
            };
        }
    }

    let a_q4 = away_prior.map_or(0.0, |p| p.q4_margin_shrunk);
    let h_q4 = home_prior.map_or(0.0, |p| p.q4_margin_shrunk);
    let a_b2b = i32::from(away_prior.is_some_and(|p| p.is_b2b));
    let h_b2b = i32::from(home_prior.is_some_and(|p| p.is_b2b));

    let ctx_json = json!({
        "awayTeam": away_team,
        "homeTeam": home_team,
        "period": period,
        "q3ScoreDiff": sub.score_diff,
        "pitQ4MarginDiff": ((a_q4 - h_q4) * 10_000.0).round() / 10_000.0,
        "b2bFatigueDiff": (h_b2b - a_b2b) as f64,
        "tacticalLateQ3RestDiff": (sub.away_tactical_late_q3_rest - sub.home_tactical_late_q3_rest) as f64,
        "oppKeyFoul4PlusDiff": (sub.home_top3_foul_4plus - sub.away_top3_foul_4plus) as f64,
        "awayStarShock": sub.away_star_shock,
        "homeStarShock": sub.home_star_shock,
    });

    // Only END_Q3 is calibrated against the Q3->Q4 L2 model; END_Q1/HALFTIME record checkpoint facts with frozen gate
    let window_regime = if period == 3 {
        "quiescent_safe"
    } else {
        "frozen"
    };

    EventCheckpointPayload {
        domain_archetype: "sports_inplay".to_owned(),
        lifecycle_stage: "quiescent_intermission".to_owned(),
        window_regime: window_regime.to_owned(),
        checkpoint_code: cp_code.to_owned(),
        invalidation_shock: false,
        shock_summary: None,
        domain_context_json: Some(ctx_json.to_string()),
        observed_at: observed_iso.to_owned(),
        known_at: Some(observed_iso.to_owned()),
    }
}
