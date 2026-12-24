"""Strict-PIT NBA Q3->Q4 Dead-Ball Ontology Causal Subgraph & L2 Residual Study.

Evaluates whether an Ontology-structured NBA Q3-end dead-ball subgraph improves out-of-sample
4th-quarter win probability and post-cost returns over BOTH the live Q3-end market quote
and two unguided control arms (trailing pre-game favorite control & score+Elo-only L2 control):

  1. Team PIT Q4 Profile (strictly `prior_date < date_iso` from completed ESPN linescores):
     - Shrinkage-smoothed season-to-date Q4 net point differential (`pit_q4_margin_diff`)
     - Shrinkage-smoothed Q3-trailing comeback win rate (`pit_q3_trail_comeback_diff`)
     - FiveThirtyEight Margin-of-Victory Elo (`pit_elo_diff`)
     - Back-to-back schedule fatigue asymmetry (`b2b_fatigue_diff`)
  2. Player & Game Q1-Q3 Subgraph (strictly `period <= 3` ESPN Play-by-Play, zero boxscore leakage):
     - Competitive-game tactical late-Q3 star rotation rest (`tactical_late_q3_rest_diff`:
       Top-2 usage star played in Q3, subbed out between 4:00 and 0:15 of Q3 with `|margin| <= 14`
       and `fouls <= 3`, cleanly separated from early-disappearance injury exits!)
     - Unannounced star disappearance / injury / ejection shock veto (`away_star_shock`,
       `home_star_shock`: Top-2 usage star from Q1-Q2 missing all of Q3 or exiting before 5:00
       of Q3 without returning, or explicit injury/ejection/6-foul disqualification)
     - Opponent Top-3 usage stars in severe 4+ personal foul trouble (`opp_key_foul_4plus_diff`)
     - Unsustainable Q1-Q3 3PT shooting variance (`opp_3pt_luck_pts_diff`)

Hyperparameter (`l2_lambda`) selection uses strictly inner `train_pool` chronological validation
(zero validation/OOS peeking), with zero free intercept around the calibrated live market logit
and non-negative domain-prior shrinkage (`w_j >= 0` on aligned causal drivers) to control
small-sample estimation error (Shen & Xiu 2026; Da, Nagel & Xiu).
Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`).
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import json
import math
import urllib.parse
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

from .alpha_study import (
    LEAGUE_AVG_3PT_PCT,
    _EXCLUDED_FOUL_KEYWORDS,
    _evaluate_trade_list,
    _logit,
    _sigmoid,
)
from .historical import _iter_dates, _parse_iso_to_utc_s
from .inplay import extract_dead_ball_checkpoints
from .kalshi_study import (
    POLYMARKET_V2_TAKER_FEE_RATE,
    _parse_kalshi_candle_quotes,
)
from .prediction_dip_study import (
    B2B_LOGIT_PENALTY,
    ELO_BASE,
    _elo_win_prob,
    _parse_candle_extremes,
    _score_forecast_series,
    _update_mov_elo,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    build_kalshi_nba_event_ticker,
    is_valid_prob,
    normalize_espn_team_abbr,
    sha256_jcs_value,
)

Q4_ONTOLOGY_ROW_SCHEMA = "monday.nba_q4_ontology_row.v2"
Q4_ONTOLOGY_REPORT_SCHEMA = "monday.nba_q4_ontology_report.v2"
Q4_ONTOLOGY_MODEL_SCHEMA = "monday.nba_q4_ontology_l2_model.v2"
Q4_ONTOLOGY_FIDELITY = "KALSHI_1M_Q3_INTERMISSION_TOP_OF_BOOK_STRICT_PIT"

# Every feature is sign-aligned so positive values hypothesize higher AWAY Q4 win probability
# relative to the live Q3 market midpoint.
Q4_ONTOLOGY_FEATURE_KEYS: tuple[str, ...] = (
    "pit_q4_margin_diff",
    "pit_q3_trail_comeback_diff",
    "pit_elo_diff",
    "b2b_fatigue_diff",
    "tactical_late_q3_rest_diff",
    "opp_key_foul_4plus_diff",
    "opp_3pt_luck_pts_diff",
)

SCORE_ONLY_CONTROL_KEYS: tuple[str, ...] = (
    "q3_score_diff",
    "pit_elo_diff",
)

INNER_CV_LAMBDA_GRID: tuple[float, ...] = (25.0, 50.0, 100.0, 200.0)

_INJURY_EJECTION_KEYWORDS = (
    "ejected",
    "ejection",
    "flagrant foul type 2",
    "locker room",
    "injured",
    "will not return",
)


def parse_espn_play_clock_secs(display_clock: str | None) -> float | None:
    """Parse ESPN play clock (`'8:08'`, `'10.5'`, `'0.0'`) into seconds remaining in period."""
    if not isinstance(display_clock, str):
        return None
    s = display_clock.strip()
    if not s:
        return None
    if ":" in s:
        parts = s.split(":")
        if len(parts) != 2:
            return None
        try:
            mins = int(parts[0])
            secs = float(parts[1])
            if mins < 0 or secs < 0.0:
                return None
            return mins * 60.0 + secs
        except ValueError:
            return None
    try:
        val = float(s)
        return val if val >= 0.0 and math.isfinite(val) else None
    except ValueError:
        return None


def _extract_quarter_scores(linescores: Any) -> dict[int, int]:
    """Extract `{1: q1, 2: q2, 3: q3, 4: q4}` integer points from ESPN competitor `linescores`."""
    out: dict[int, int] = {}
    if not isinstance(linescores, list):
        return out
    for item in linescores:
        if not isinstance(item, dict):
            continue
        p = item.get("period")
        v = item.get("value")
        if isinstance(p, int) and p >= 1 and isinstance(v, (int, float)) and math.isfinite(v):
            out[p] = int(round(float(v)))
    return out


def compute_strict_pit_q4_team_profiles(
    season_games: list[dict[str, Any]],
    *,
    q4_prior_games: float = 8.0,
    comeback_prior_games: float = 4.0,
    comeback_prior_rate: float = 0.22,
) -> list[dict[str, Any]]:
    """Compute strictly PIT team Q4 net margin, Q3-trailing comeback rate, Elo, and B2B fatigue.

    Day-batch PIT invariant: all games on `date_iso` use ONLY completed games from strictly
    earlier calendar days (`prior_date < date_iso`).
    """
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in season_games:
        by_date[str(g["date_iso"])].append(g)

    elos: dict[str, float] = defaultdict(lambda: ELO_BASE)
    q4_margins: dict[str, list[int]] = defaultdict(list)
    trail_q3_outcomes: dict[str, list[int]] = defaultdict(list)
    played_dates: dict[str, list[dt.date]] = defaultdict(list)

    enriched: list[dict[str, Any]] = []
    for date_iso in sorted(by_date):
        cur_date = dt.date.fromisoformat(date_iso)
        day_games = sorted(
            by_date[date_iso],
            key=lambda g: (int(g["tipoff_utc_s"]), str(g["ev_id"])),
        )

        for g in day_games:
            away = g["away_team"]
            home = g["home_team"]
            a_elo = elos[away]
            h_elo = elos[home]

            a_q4_list = q4_margins[away]
            h_q4_list = q4_margins[home]
            a_q4_shrunk = sum(a_q4_list) / (len(a_q4_list) + q4_prior_games)
            h_q4_shrunk = sum(h_q4_list) / (len(h_q4_list) + q4_prior_games)

            a_cb_list = trail_q3_outcomes[away]
            h_cb_list = trail_q3_outcomes[home]
            a_cb_rate = (sum(a_cb_list) + comeback_prior_games * comeback_prior_rate) / (
                len(a_cb_list) + comeback_prior_games
            )
            h_cb_rate = (sum(h_cb_list) + comeback_prior_games * comeback_prior_rate) / (
                len(h_cb_list) + comeback_prior_games
            )

            def _rest(team: str) -> tuple[int, int, int]:
                dates = played_dates[team]
                if not dates:
                    return 3, 0, 0
                delta = (cur_date - dates[-1]).days
                return max(1, min(delta, 5)), (1 if delta == 1 else 0), sum(
                    1 for d in dates if 1 <= (cur_date - d).days <= 5
                )

            a_rest, a_b2b, a_6d = _rest(away)
            h_rest, h_b2b, h_6d = _rest(home)
            elo_away_p = _elo_win_prob(a_elo, h_elo)
            pre_prior_p = _sigmoid(_logit(elo_away_p) - B2B_LOGIT_PENALTY * float(a_b2b - h_b2b))

            enriched.append(
                {
                    **g,
                    "team_pit": {
                        "away_elo": round(a_elo, 3),
                        "home_elo": round(h_elo, 3),
                        "pit_elo_diff": round((a_elo - h_elo) / 100.0, 4),
                        "pre_prior_away_prob": round(pre_prior_p, 6),
                        "away_q4_margin_shrunk": round(a_q4_shrunk, 4),
                        "home_q4_margin_shrunk": round(h_q4_shrunk, 4),
                        "pit_q4_margin_diff": round(a_q4_shrunk - h_q4_shrunk, 4),
                        "away_q3_trail_comeback_rate": round(a_cb_rate, 4),
                        "home_q3_trail_comeback_rate": round(h_cb_rate, 4),
                        "pit_q3_trail_comeback_diff": round(a_cb_rate - h_cb_rate, 4),
                        "away_rest_days": a_rest,
                        "home_rest_days": h_rest,
                        "away_is_b2b": a_b2b,
                        "home_is_b2b": h_b2b,
                        "b2b_fatigue_diff": float(h_b2b - a_b2b),
                        "games_6d_fatigue_diff": float(h_6d - a_6d),
                        "away_prior_games": len(a_q4_list),
                        "home_prior_games": len(h_q4_list),
                    },
                }
            )

        for g in day_games:
            away = g["away_team"]
            home = g["home_team"]
            a_sc = int(g["final_away_score"])
            h_sc = int(g["final_home_score"])
            new_a, new_h = _update_mov_elo(
                elos[away], elos[home], away_score=a_sc, home_score=h_sc
            )
            elos[away] = new_a
            elos[home] = new_h
            played_dates[away].append(cur_date)
            played_dates[home].append(cur_date)

            a_qs: dict[int, int] = g.get("away_quarters") or {}
            h_qs: dict[int, int] = g.get("home_quarters") or {}
            if all(q in a_qs and q in h_qs for q in (1, 2, 3, 4)):
                q4_diff_a = int(a_qs[4]) - int(h_qs[4])
                q4_margins[away].append(q4_diff_a)
                q4_margins[home].append(-q4_diff_a)

                a_q3_cum = a_qs[1] + a_qs[2] + a_qs[3]
                h_q3_cum = h_qs[1] + h_qs[2] + h_qs[3]
                if a_q3_cum < h_q3_cum:
                    trail_q3_outcomes[away].append(1 if a_sc > h_sc else 0)
                elif h_q3_cum < a_q3_cum:
                    trail_q3_outcomes[home].append(1 if h_sc > a_sc else 0)

    return enriched


def extract_q3_end_player_and_game_subgraph(
    summary: dict[str, Any],
    *,
    away_team: str,
    home_team: str,
    q3_window_start_s: int,
) -> dict[str, Any] | None:
    """Extract strictly Q1-Q3 (`period <= 3`) player rotation, foul trouble, 3PT variance, and shocks.

    Distinguishes:
      - `tactical_late_q3_rest`: Top-2 usage star played in Q3, was subbed out between 4:00 (240s)
        and 0:15 (15s) of Q3 while the game was competitive (`|score_diff| <= 14`) and `fouls <= 3`,
        and did NOT re-enter before 0:00 of Q3.
      - `star_shock` (Ontology invalidation shock): Top-2 Q1-Q2 usage star disappeared completely
        from Q3 (`q3_appearances == 0`) or exited before 5:00 (300s) of Q3 without returning in a
        competitive game, or suffered an explicit injury/ejection/6-foul disqualification.
    """
    box_teams = (summary.get("boxscore") or {}).get("teams") or []
    team_id_to_side: dict[str, str] = {}
    for entry in box_teams:
        team_obj = entry.get("team") or {}
        tid = str(team_obj.get("id") or "").strip()
        abbr = normalize_espn_team_abbr(str(team_obj.get("abbreviation") or ""))
        if tid and abbr == away_team:
            team_id_to_side[tid] = "away"
        elif tid and abbr == home_team:
            team_id_to_side[tid] = "home"
    if set(team_id_to_side.values()) != {"away", "home"}:
        return None

    plays = summary.get("plays") or []
    stats: dict[str, dict[str, int]] = {
        "away": {"fg3a": 0, "fg3m": 0, "fg2a": 0, "fg2m": 0, "fta": 0, "ftm": 0, "tov": 0},
        "home": {"fg3a": 0, "fg3m": 0, "fg2a": 0, "fg2m": 0, "fta": 0, "ftm": 0, "tov": 0},
    }
    fouls_by_player: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    usage_q1_q3: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    usage_q1_q2: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    first_seen_q1_q3: dict[str, dict[str, int]] = {"away": {}, "home": {}}
    first_seen_q1_q2: dict[str, dict[str, int]] = {"away": {}, "home": {}}
    next_seen_seq: dict[str, int] = {"away": 0, "home": 0}
    q3_appearances: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    on_court_q3: dict[str, dict[str, bool]] = {"away": {}, "home": {}}
    last_sub_out_q3: dict[str, dict[str, tuple[float, int]]] = {"away": {}, "home": {}}
    disqualified_or_shock: dict[str, set[str]] = {"away": set(), "home": set()}

    q1_q3_play_count = 0
    last_away_score: int | None = None
    last_home_score: int | None = None

    for play in plays:
        period_num = (play.get("period") or {}).get("number")
        if not isinstance(period_num, int) or period_num < 1 or period_num > 3:
            continue
        wc_raw = play.get("wallclock")
        if isinstance(wc_raw, str) and wc_raw.strip():
            wc_s = _parse_iso_to_utc_s(wc_raw)
            if wc_s is not None and wc_s > q3_window_start_s + 5:
                continue

        q1_q3_play_count += 1
        if isinstance(play.get("awayScore"), int) and isinstance(play.get("homeScore"), int):
            last_away_score = int(play["awayScore"])
            last_home_score = int(play["homeScore"])
        cur_diff = (
            (last_away_score - last_home_score)
            if (last_away_score is not None and last_home_score is not None)
            else 0
        )

        tid = str((play.get("team") or {}).get("id") or "").strip()
        side = team_id_to_side.get(tid)
        if side is None:
            continue

        clock_secs = parse_espn_play_clock_secs((play.get("clock") or {}).get("displayValue"))
        participants = play.get("participants") or []
        ath_ids: list[str] = []
        for p in participants:
            if isinstance(p, dict):
                aid = (p.get("athlete") or {}).get("id")
                if aid is not None and str(aid).strip():
                    ath_ids.append(str(aid).strip())
        primary_ath = ath_ids[0] if ath_ids else None

        type_text = str((play.get("type") or {}).get("text") or "").lower()
        full_text = str(play.get("text") or "").lower()
        scoring = bool(play.get("scoringPlay"))
        shooting = bool(play.get("shootingPlay"))
        pts_att = play.get("pointsAttempted")

        if period_num == 3 and "substitution" in type_text:
            if len(ath_ids) >= 1:
                on_court_q3[side][ath_ids[0]] = True
                q3_appearances[side][ath_ids[0]] += 1
            if len(ath_ids) >= 2:
                on_court_q3[side][ath_ids[1]] = False
                q3_appearances[side][ath_ids[1]] += 1
                if clock_secs is not None:
                    last_sub_out_q3[side][ath_ids[1]] = (clock_secs, abs(cur_diff))
            continue

        if period_num == 3 and primary_ath is not None:
            q3_appearances[side][primary_ath] += 1
            if on_court_q3[side].get(primary_ath) is not False:
                on_court_q3[side][primary_ath] = True

        if any(kw in full_text or kw in type_text for kw in _INJURY_EJECTION_KEYWORDS):
            if primary_ath is not None:
                disqualified_or_shock[side].add(primary_ath)

        def _add_usage(ath: str | None, pts: int) -> None:
            if not ath:
                return
            if ath not in first_seen_q1_q3[side]:
                first_seen_q1_q3[side][ath] = next_seen_seq[side]
                next_seen_seq[side] += 1
            usage_q1_q3[side][ath] += pts
            if period_num <= 2:
                if ath not in first_seen_q1_q2[side]:
                    first_seen_q1_q2[side][ath] = next_seen_seq[side]
                    next_seen_seq[side] += 1
                usage_q1_q2[side][ath] += pts

        if shooting and isinstance(pts_att, int):
            if pts_att in (2, 3):
                if pts_att == 3:
                    stats[side]["fg3a"] += 1
                    if scoring:
                        stats[side]["fg3m"] += 1
                else:
                    stats[side]["fg2a"] += 1
                    if scoring:
                        stats[side]["fg2m"] += 1
                _add_usage(primary_ath, 100)
                if scoring and len(ath_ids) >= 2:
                    assister = ath_ids[1]
                    if period_num == 3:
                        q3_appearances[side][assister] += 1
                        if on_court_q3[side].get(assister) is not False:
                            on_court_q3[side][assister] = True
                    _add_usage(assister, 35)
            elif pts_att == 1:
                stats[side]["fta"] += 1
                if scoring:
                    stats[side]["ftm"] += 1
                _add_usage(primary_ath, 44)

        if "turnover" in type_text:
            stats[side]["tov"] += 1
            _add_usage(primary_ath, 100)

        if (
            "foul" in type_text
            and not any(k in type_text for k in _EXCLUDED_FOUL_KEYWORDS)
            and primary_ath is not None
        ):
            fouls_by_player[side][primary_ath] += 1
            if fouls_by_player[side][primary_ath] >= 6:
                disqualified_or_shock[side].add(primary_ath)

    if q1_q3_play_count < 90 or last_away_score is None or last_home_score is None:
        return None
    if (stats["away"]["fg3a"] + stats["away"]["fg2a"]) == 0 or (
        stats["home"]["fg3a"] + stats["home"]["fg2a"]
    ) == 0:
        return None

    q3_abs_margin = abs(last_away_score - last_home_score)
    away_3pt_luck = 3.0 * (stats["away"]["fg3m"] - LEAGUE_AVG_3PT_PCT * stats["away"]["fg3a"])
    home_3pt_luck = 3.0 * (stats["home"]["fg3m"] - LEAGUE_AVG_3PT_PCT * stats["home"]["fg3a"])

    def _top_n_by_usage(
        usage_map: Counter[str],
        seen_map: dict[str, int],
        n: int,
        min_usage: int = 1,
    ) -> list[str]:
        ordered = sorted(
            ((ath, u) for ath, u in usage_map.items() if u >= min_usage),
            key=lambda kv: (-kv[1], seen_map.get(kv[0], 10**9), kv[0]),
        )
        return [ath for ath, _ in ordered[:n]]

    def _side_player_semantics(side: str) -> dict[str, Any]:
        top2 = _top_n_by_usage(usage_q1_q3[side], first_seen_q1_q3[side], 2, 1)
        top2_h1 = _top_n_by_usage(usage_q1_q2[side], first_seen_q1_q2[side], 2, 300)
        top3 = _top_n_by_usage(usage_q1_q3[side], first_seen_q1_q3[side], 3, 1)
        fc = fouls_by_player[side]

        tactical_rest = 0
        star_shock = 0
        for ath in set(top2) | set(top2_h1):
            if ath in disqualified_or_shock[side]:
                star_shock += 1
                continue
            # Unexplained Q3 disappearance of a high-usage H1 star in a competitive game
            if ath in top2_h1 and q3_appearances[side].get(ath, 0) == 0 and q3_abs_margin <= 18:
                star_shock += 1
                continue
            sub_info = last_sub_out_q3[side].get(ath)
            if (
                ath in top2_h1
                and on_court_q3[side].get(ath) is False
                and sub_info is not None
                and sub_info[0] > 330.0
                and fc.get(ath, 0) <= 3
                and q3_abs_margin <= 16
            ):
                # Exited in the first 6.5 mins of Q3 with low fouls and never returned -> probable injury exit
                star_shock += 1
                continue

        for ath in top2:
            if ath in disqualified_or_shock[side]:
                continue
            sub_info = last_sub_out_q3[side].get(ath)
            if (
                q3_appearances[side].get(ath, 0) >= 2
                and on_court_q3[side].get(ath) is False
                and sub_info is not None
                and 15.0 <= sub_info[0] <= 240.0
                and sub_info[1] <= 14
                and q3_abs_margin <= 14
                and fc.get(ath, 0) <= 3
            ):
                tactical_rest += 1

        top3_foul_4plus = sum(1 for ath in top3 if fc.get(ath, 0) >= 4)
        return {
            "tactical_late_q3_rest": tactical_rest,
            "top3_foul_4plus": top3_foul_4plus,
            "star_shock": star_shock,
        }

    away_sem = _side_player_semantics("away")
    home_sem = _side_player_semantics("home")

    return {
        "q1_q3_play_count": q1_q3_play_count,
        "q3_away_score": last_away_score,
        "q3_home_score": last_home_score,
        "q3_score_diff": last_away_score - last_home_score,
        "away_fg3a": stats["away"]["fg3a"],
        "away_fg3m": stats["away"]["fg3m"],
        "home_fg3a": stats["home"]["fg3a"],
        "home_fg3m": stats["home"]["fg3m"],
        "away_3pt_luck_pts": round(away_3pt_luck, 4),
        "home_3pt_luck_pts": round(home_3pt_luck, 4),
        "opp_3pt_luck_pts_diff": round(home_3pt_luck - away_3pt_luck, 4),
        "away_tactical_late_q3_rest": away_sem["tactical_late_q3_rest"],
        "home_tactical_late_q3_rest": home_sem["tactical_late_q3_rest"],
        "tactical_late_q3_rest_diff": float(
            away_sem["tactical_late_q3_rest"] - home_sem["tactical_late_q3_rest"]
        ),
        "away_top3_foul_4plus": away_sem["top3_foul_4plus"],
        "home_top3_foul_4plus": home_sem["top3_foul_4plus"],
        "opp_key_foul_4plus_diff": float(home_sem["top3_foul_4plus"] - away_sem["top3_foul_4plus"]),
        "away_star_shock": away_sem["star_shock"],
        "home_star_shock": home_sem["star_shock"],
    }


def _enrich_game_q3_dead_ball(
    game: dict[str, Any],
    *,
    dead_ball_buffer_secs: int,
    fetch_fn: Any,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    date_iso = game["date_iso"]
    away_team = game["away_team"]
    home_team = game["home_team"]
    espn_winner = game["winner_team"]
    tipoff_ts = int(game["tipoff_utc_s"])
    ev_id = game["ev_id"]
    poly_slug = f"nba-{away_team.lower()}-{home_team.lower()}-{date_iso}"
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away_team, home_team)
    away_ticker = f"{event_ticker}-{away_team}"
    home_ticker = f"{event_ticker}-{home_team}"

    try:
        ke = fetch_fn(f"https://api.elections.kalshi.com/trade-api/v2/events/{event_ticker}")
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"kalshi_event_error:{exc}"}
    mkts = ke.get("markets") or []
    away_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == away_ticker), None)
    home_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == home_ticker), None)
    if not away_mkt or not home_mkt:
        return None, {"event_ticker": event_ticker, "reason": "missing_kalshi_markets"}
    if away_mkt.get("status") != "finalized" or home_mkt.get("status") != "finalized":
        return None, {"event_ticker": event_ticker, "reason": "kalshi_not_finalized"}
    away_res = str(away_mkt.get("result", "")).lower()
    home_res = str(home_mkt.get("result", "")).lower()
    if {away_res, home_res} != {"yes", "no"}:
        return None, {"event_ticker": event_ticker, "reason": "kalshi_ambiguous_result"}
    kalshi_winner = away_team if away_res == "yes" else home_team
    if kalshi_winner != espn_winner:
        return None, {"event_ticker": event_ticker, "reason": "winner_mismatch"}
    settled_utc_ms = _parse_iso_to_utc_ms(away_mkt.get("settlement_ts"))
    if settled_utc_ms is None:
        return None, {"event_ticker": event_ticker, "reason": "missing_settlement_ts"}

    try:
        summ = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary?event={ev_id}"
        )
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"espn_summary_error:{exc}"}

    all_cps = extract_dead_ball_checkpoints(
        summ.get("plays") or [],
        min_secs_remaining=180,
        dead_ball_buffer_secs=dead_ball_buffer_secs,
    )
    q3_cps = [
        cp
        for cp in all_cps
        if cp["regime"] == "quarter_break" and int(cp["period"]) == 3
    ]
    if not q3_cps:
        return None, {"event_ticker": event_ticker, "reason": "missing_q3_dead_ball_window"}
    q3_cp = q3_cps[-1]
    win_start_s = int(q3_cp["window_start_s"])
    win_end_s = int(q3_cp["window_end_s"])

    subgraph = extract_q3_end_player_and_game_subgraph(
        summ,
        away_team=away_team,
        home_team=home_team,
        q3_window_start_s=win_start_s,
    )
    if subgraph is None:
        return None, {"event_ticker": event_ticker, "reason": "incomplete_q1_q3_pbp"}

    fetch_start = tipoff_ts - 3600
    fetch_end = win_end_s + 180
    url = (
        f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
        f"markets/{away_ticker}/candlesticks?"
        + urllib.parse.urlencode(
            {"start_ts": str(fetch_start), "end_ts": str(fetch_end), "period_interval": "1"}
        )
    )
    try:
        kc_raw = fetch_fn(url)
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"kalshi_candles_error:{exc}"}
    raw_candles = (kc_raw.get("candlesticks") if isinstance(kc_raw, dict) else []) or []
    quote_pts = [q for c in raw_candles if (q := _parse_kalshi_candle_quotes(c)) is not None]
    quote_pts.sort(key=lambda q: q[0])

    pre_quotes = [q for q in quote_pts if q[0] <= tipoff_ts - 180]
    if not pre_quotes:
        return None, {"event_ticker": event_ticker, "reason": "missing_pregame_quote"}
    pre_ts, pre_bid, pre_ask, pre_mid = pre_quotes[-1]

    q3_quotes = [q for q in quote_pts if win_start_s <= q[0] <= win_end_s]
    if not q3_quotes:
        return None, {"event_ticker": event_ticker, "reason": "missing_q3_dead_ball_quote"}
    q3_ts, q3_bid, q3_ask, q3_mid = q3_quotes[0]

    # STRICT post-placement complete 1-minute candle window (`(ts - 60) >= q3_ts` and `ts <= win_end_s`):
    # `q3_bid` is the close bid at `q3_ts`, so intra-minute prices on `q3_ts` (or partial bars straddling `q3_ts`)
    # occurred prior to resting quote placement and MUST NOT count as Maker fills.
    dead_ball_ask_lows: list[float] = []
    dead_ball_bid_highs: list[float] = []
    for c in raw_candles:
        ex = _parse_candle_extremes(c)
        if ex is None:
            continue
        ts, a_low, b_high = ex
        if (ts - 60) >= q3_ts and ts <= win_end_s:
            if a_low is not None:
                dead_ball_ask_lows.append(a_low)
            if b_high is not None:
                dead_ball_bid_highs.append(b_high)

    merged_features = {
        **game["team_pit"],
        **subgraph,
        "q3_score_diff": float(subgraph["q3_score_diff"]),
    }

    return (
        {
            "schema_version": Q4_ONTOLOGY_ROW_SCHEMA,
            "data_fidelity": Q4_ONTOLOGY_FIDELITY,
            "date_iso": date_iso,
            "poly_slug": poly_slug,
            "kalshi_event_ticker": event_ticker,
            "away_team": away_team,
            "home_team": home_team,
            "winner_team": espn_winner,
            "final_away_score": int(game["final_away_score"]),
            "final_home_score": int(game["final_home_score"]),
            "tipoff_utc_s": tipoff_ts,
            "settled_utc_ms": settled_utc_ms,
            "pregame_candle_end_ts": pre_ts,
            "pregame_away_bid": pre_bid,
            "pregame_away_ask": pre_ask,
            "pregame_away_mid": pre_mid,
            "q3_window_start_s": win_start_s,
            "q3_window_end_s": win_end_s,
            "q3_candle_end_ts": q3_ts,
            "q3_away_bid": q3_bid,
            "q3_away_ask": q3_ask,
            "q3_away_mid": q3_mid,
            "q3_deadball_min_away_ask_low": min(dead_ball_ask_lows) if dead_ball_ask_lows else None,
            "q3_deadball_min_home_ask_low": (
                round(1.0 - max(dead_ball_bid_highs), 6) if dead_ball_bid_highs else None
            ),
            "features": merged_features,
        },
        None,
    )


def fetch_q4_ontology_dataset(
    season_start_date: str,
    eval_start_date: str,
    end_date: str,
    out_path: Path,
    *,
    dead_ball_buffer_secs: int = 30,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch full-season ESPN linescores for PIT Q4 team ratings + Q3 dead-ball PBP & Kalshi quotes."""
    season_games: list[dict[str, Any]] = []
    for date_iso in _iter_dates(season_start_date, end_date):
        compact = date_iso.replace("-", "")
        sb = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
        )
        for ev in sb.get("events") or []:
            if (ev.get("season") or {}).get("type") not in (2, 3):
                continue
            comps = ev.get("competitions") or []
            if not comps:
                continue
            comp = comps[0]
            if not ((comp.get("status") or {}).get("type") or {}).get("completed"):
                continue
            away_c = next((c for c in comp.get("competitors", []) if c.get("homeAway") == "away"), None)
            home_c = next((c for c in comp.get("competitors", []) if c.get("homeAway") == "home"), None)
            if not away_c or not home_c:
                continue
            away_team = normalize_espn_team_abbr((away_c.get("team") or {}).get("abbreviation", ""))
            home_team = normalize_espn_team_abbr((home_c.get("team") or {}).get("abbreviation", ""))
            if not away_team or not home_team:
                continue
            tipoff_ts = _parse_iso_to_utc_s(ev.get("date"))
            if tipoff_ts is None:
                continue
            try:
                a_sc = int(away_c.get("score"))
                h_sc = int(home_c.get("score"))
            except (TypeError, ValueError):
                continue
            if a_sc == h_sc:
                continue
            ev_id = str(ev.get("id") or "").strip()
            if not ev_id:
                continue
            season_games.append(
                {
                    "date_iso": date_iso,
                    "ev_id": ev_id,
                    "away_team": away_team,
                    "home_team": home_team,
                    "winner_team": away_team if a_sc > h_sc else home_team,
                    "final_away_score": a_sc,
                    "final_home_score": h_sc,
                    "away_quarters": _extract_quarter_scores(away_c.get("linescores")),
                    "home_quarters": _extract_quarter_scores(home_c.get("linescores")),
                    "tipoff_utc_s": tipoff_ts,
                }
            )

    pit_games = compute_strict_pit_q4_team_profiles(season_games)
    eval_candidates = [g for g in pit_games if eval_start_date <= g["date_iso"] <= end_date]

    rows: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [
            pool.submit(
                _enrich_game_q3_dead_ball,
                g,
                dead_ball_buffer_secs=dead_ball_buffer_secs,
                fetch_fn=fetch_fn,
            )
            for g in eval_candidates
        ]
        for fut in concurrent.futures.as_completed(futs):
            row, err = fut.result()
            if err is not None:
                skipped.append(err)
            elif row is not None:
                rows.append(row)

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as fh:
        for r in rows:
            fh.write(json.dumps(r, sort_keys=True, separators=(",", ":")) + "\n")

    return {
        "schema_version": "monday.nba_q4_ontology_fetch_manifest.v2",
        "data_fidelity": Q4_ONTOLOGY_FIDELITY,
        "season_start_date": season_start_date,
        "eval_date_range": [eval_start_date, end_date],
        "regular_season_games_indexed": len(pit_games),
        "eval_candidates": len(eval_candidates),
        "games_written": len(rows),
        "games_skipped": len(skipped),
        "skip_reasons": dict(Counter(str(s.get("reason", "unknown")).split(":")[0] for s in skipped)),
        "dataset_path": str(out_path),
    }


def _fit_zero_intercept_l2_residual(
    x_rows: list[list[float]],
    offsets: list[float],
    y_vals: list[float],
    *,
    l2_lambda: float,
    non_negative: bool,
) -> tuple[list[float], bool]:
    """Fit zero-intercept L2-penalized logistic residual `sigmoid(offset + w^T x)`.

    Keeping intercept = 0 anchors predictions strictly around the unbiased live market midpoint
    (avoiding small-sample home/away drift), while optional `non_negative=True` projects onto
    sign-aligned domain priors (`w_j >= 0`) via projected gradient / L-BFGS-B style backtracking.
    """
    if not math.isfinite(l2_lambda) or l2_lambda < 0.0:
        raise ValueError(f"l2_lambda must be a finite number >= 0.0, got {l2_lambda}")
    if not x_rows:
        return [], False
    d = len(x_rows[0])
    w = [0.0] * d

    def _loss(cand: list[float]) -> float:
        tot = 0.5 * l2_lambda * sum(wj * wj for wj in cand)
        for xi, off, yi in zip(x_rows, offsets, y_vals):
            z = off + sum(wj * xij for wj, xij in zip(cand, xi))
            p = _sigmoid(z)
            cp = min(max(p, 1e-12), 1.0 - 1e-12)
            tot += -(yi * math.log(cp) + (1.0 - yi) * math.log(1.0 - cp))
        return tot

    cur_loss = _loss(w)
    for _ in range(80):
        grad = [l2_lambda * w[j] for j in range(d)]
        diag_h = [l2_lambda for _ in range(d)]
        for xi, off, yi in zip(x_rows, offsets, y_vals):
            p = _sigmoid(off + sum(wj * xij for wj, xij in zip(w, xi)))
            err = p - yi
            wt = max(p * (1.0 - p), 1e-6)
            for j in range(d):
                grad[j] += err * xi[j]
                diag_h[j] += wt * xi[j] * xi[j]

        # Projected optimality check
        eff_grad = [
            (0.0 if (non_negative and w[j] <= 1e-12 and grad[j] > 0.0) else grad[j])
            for j in range(d)
        ]
        if max(abs(g) for g in eff_grad) < 1e-6:
            return w, True

        alpha = 1.0
        moved = False
        for _ in range(25):
            cand = [
                w[j] if diag_h[j] <= 1e-12 else (w[j] - alpha * (grad[j] / diag_h[j]))
                for j in range(d)
            ]
            if non_negative:
                cand = [max(0.0, c) for c in cand]
            c_loss = _loss(cand)
            if math.isfinite(c_loss) and c_loss <= cur_loss - 1e-6:
                w = cand
                cur_loss = c_loss
                moved = True
                break
            alpha *= 0.5
        if not moved:
            break

    return w, True


def _standardize_and_fit_residual(
    train_pool: list[dict[str, Any]],
    feat_keys: tuple[str, ...],
    *,
    l2_lambda: float | None,
    non_negative: bool,
) -> tuple[dict[str, float], dict[str, float], list[float], float, bool]:
    """Standardize features on `train_pool` and select `l2_lambda` strictly via PIT-isolated inner split."""
    if l2_lambda is not None and (not math.isfinite(l2_lambda) or l2_lambda < 0.0):
        raise ValueError(f"l2_lambda must be a finite number >= 0.0, got {l2_lambda}")
    chosen_lambda = l2_lambda
    if chosen_lambda is None:
        if len(train_pool) >= 40:
            target_idx = int(len(train_pool) * 0.7)
            val_start_date = str(train_pool[min(target_idx, len(train_pool) - 1)].get("date_iso") or "")
            inner_val = [r for r in train_pool if str(r.get("date_iso") or "") >= val_start_date]
            if len(inner_val) == len(train_pool):
                distinct_dates = sorted({str(r.get("date_iso") or "") for r in train_pool})
                if len(distinct_dates) >= 2:
                    val_start_date = distinct_dates[max(1, int(len(distinct_dates) * 0.7))]
                    inner_val = [r for r in train_pool if str(r.get("date_iso") or "") >= val_start_date]
                else:
                    inner_val = []
            if inner_val:
                first_val_decision_ms = min(
                    min(
                        int(r.get("tipoff_utc_s", 0)) * 1000,
                        int(r.get("q3_candle_end_ts", r.get("tipoff_utc_s", 0))) * 1000,
                    )
                    for r in inner_val
                )
                inner_tr = [
                    r
                    for r in train_pool
                    if str(r.get("date_iso") or "") < val_start_date
                    and int(r.get("settled_utc_ms", 0)) <= first_val_decision_ms
                ]
            else:
                inner_tr = []
            if len(inner_tr) >= 15 and len(inner_val) >= 5:
                best_lam = INNER_CV_LAMBDA_GRID[1]
                best_brier = float("inf")
                for lam in INNER_CV_LAMBDA_GRID:
                    m_i, s_i, w_i, _, _ = _standardize_and_fit_residual(
                        inner_tr, feat_keys, l2_lambda=lam, non_negative=non_negative
                    )
                    preds = []
                    ys = []
                    for r in inner_val:
                        xv = [(float(r["features"][k]) - m_i[k]) / s_i[k] for k in feat_keys]
                        p = _sigmoid(_logit(float(r["q3_away_mid"])) + sum(wj * xj for wj, xj in zip(w_i, xv)))
                        preds.append(p)
                        ys.append(1.0 if r["winner_team"] == r["away_team"] else 0.0)
                    brier = sum((p - y) ** 2 for p, y in zip(preds, ys)) / max(1, len(ys))
                    if brier < best_brier:
                        best_brier = brier
                        best_lam = lam
                chosen_lambda = best_lam
            else:
                chosen_lambda = 50.0
        else:
            chosen_lambda = 50.0

    means: dict[str, float] = {}
    stds: dict[str, float] = {}
    for k in feat_keys:
        vals = [float(r["features"][k]) for r in train_pool]
        mu = sum(vals) / len(vals)
        var = sum((v - mu) ** 2 for v in vals) / len(vals)
        means[k] = mu
        stds[k] = math.sqrt(var) if var > 1e-12 else 1.0

    x_tr = [
        [(float(r["features"][k]) - means[k]) / stds[k] for k in feat_keys]
        for r in train_pool
    ]
    y_tr = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in train_pool]
    off_tr = [_logit(float(r["q3_away_mid"])) for r in train_pool]
    weights, ok = _fit_zero_intercept_l2_residual(
        x_tr, off_tr, y_tr, l2_lambda=chosen_lambda, non_negative=non_negative
    )
    return means, stds, weights, chosen_lambda, ok


def predict_q4_away_win_prob(
    row_features: dict[str, Any],
    q3_away_mid: float,
    *,
    feat_keys: tuple[str, ...],
    means: dict[str, float],
    stds: dict[str, float],
    weights: list[float],
) -> tuple[float, bool, bool]:
    """Compute Q4 posterior win probability + Ontology shock-veto flags (`away_veto`, `home_veto`)."""
    xv = [(float(row_features[k]) - float(means[k])) / float(stds[k]) for k in feat_keys]
    raw_p = _sigmoid(_logit(q3_away_mid) + sum(wj * xj for wj, xj in zip(weights, xv)))
    away_veto = int(row_features.get("away_star_shock", 0)) > 0
    home_veto = int(row_features.get("home_star_shock", 0)) > 0
    return raw_p, away_veto, home_veto


def _evaluate_q3_dead_ball_arms(
    oos_items: list[tuple[dict[str, Any], float, bool, bool]],
    *,
    min_edge_prob: float,
    require_trailing: bool,
    fee_rate: float,
    passive_maker: bool,
    fixed_stake_usd: float = 100.0,
) -> dict[str, Any]:
    trades: list[dict[str, Any]] = []
    eligible = 0
    for r, pred_away, away_veto, home_veto in oos_items:
        sd = int(round(float(r["features"]["q3_score_diff"])))
        # Restrict active Q4 reversal betting to competitive games (|q3_score_diff| <= 14)
        if abs(sd) > 14:
            continue
        q3_a_bid = float(r["q3_away_bid"])
        q3_a_ask = float(r["q3_away_ask"])
        q3_h_bid = round(1.0 - q3_a_ask, 6)
        q3_h_ask = round(1.0 - q3_a_bid, 6)

        cand_sides: list[tuple[bool, float, float]] = []
        if not away_veto and (not require_trailing or sd < 0):
            px = q3_a_bid if passive_maker else q3_a_ask
            if is_valid_prob(px) and 0.08 <= px <= 0.90:
                fee = 0.0 if passive_maker else fee_rate * px * (1.0 - px)
                net_edge = pred_away - (px + fee)
                if net_edge >= min_edge_prob:
                    cand_sides.append((True, px, pred_away))

        pred_home = 1.0 - pred_away
        if not home_veto and (not require_trailing or sd > 0):
            px = q3_h_bid if passive_maker else q3_h_ask
            if is_valid_prob(px) and 0.08 <= px <= 0.90:
                fee = 0.0 if passive_maker else fee_rate * px * (1.0 - px)
                net_edge = pred_home - (px + fee)
                if net_edge >= min_edge_prob:
                    cand_sides.append((False, px, pred_home))

        if not cand_sides:
            continue
        cand_sides.sort(key=lambda item: item[2] - item[1], reverse=True)
        buy_away, entry_px, fair_p = cand_sides[0]

        if passive_maker:
            min_ask = (
                r.get("q3_deadball_min_away_ask_low")
                if buy_away
                else r.get("q3_deadball_min_home_ask_low")
            )
            if min_ask is None:
                continue
            eligible += 1
            # Strict dead-ball trade-through: ask must cross strictly below resting bid by 1c inside Q3 break
            if float(min_ask) > (entry_px - 0.01 + 1e-9):
                continue
        else:
            eligible += 1

        won = (r["winner_team"] == r["away_team"]) if buy_away else (r["winner_team"] == r["home_team"])
        trades.append(
            {
                "poly_slug": r["poly_slug"],
                "settled_utc_ms": r["settled_utc_ms"],
                "entry_ask": entry_px,
                "fair_prob": fair_p,
                "won": won,
                "fixed_stake_usd": fixed_stake_usd,
            }
        )

    eff_fee = 0.0 if passive_maker else fee_rate
    summary = _evaluate_trade_list(trades, fee_rate=eff_fee)
    return {
        "execution_tier": (
            "q3_dead_ball_only_zero_fee_maker_1c_through"
            if passive_maker
            else "q3_dead_ball_real_ask_taker"
        ),
        "min_edge_bps": round(min_edge_prob * 10_000.0, 1),
        "require_trailing_q3": require_trailing,
        "eligible_signals": eligible,
        "fill_rate": round(summary["trades"] / eligible, 4) if eligible > 0 else 0.0,
        **summary,
    }


def run_q4_ontology_study(
    dataset_path: Path,
    *,
    min_train_games: int = 80,
    l2_lambda: float | None = None,
    artifact_out_path: Path | None = None,
) -> dict[str, Any]:
    """Run chronological Walk-Forward OOS evaluation of the NBA Q3->Q4 Ontology L2 model."""
    raw_bytes = dataset_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})

    rows: list[dict[str, Any]] = []
    pit_violations = 0
    for line in raw_bytes.decode("utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        r = json.loads(s)
        if r.get("schema_version") != Q4_ONTOLOGY_ROW_SCHEMA:
            raise ValueError(f"Unsupported schema_version: {r.get('schema_version')}")
        if int(r["pregame_candle_end_ts"]) > int(r["tipoff_utc_s"]) - 180:
            pit_violations += 1
            continue
        if not (int(r["q3_window_start_s"]) <= int(r["q3_candle_end_ts"]) <= int(r["q3_window_end_s"])):
            pit_violations += 1
            continue
        rows.append(r)

    if not rows:
        raise ValueError(f"No valid Q3 dead-ball rows in {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    dates = sorted({r["date_iso"] for r in rows})
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        by_date[r["date_iso"]].append(r)

    oos_rows: list[dict[str, Any]] = []
    oos_q3_mkt: list[float] = []
    oos_outcomes: list[float] = []
    oos_ctrl_score_only: list[float] = []
    oos_ontology_l2: list[float] = []

    ontology_items: list[tuple[dict[str, Any], float, bool, bool]] = []
    ctrl_score_items: list[tuple[dict[str, Any], float, bool, bool]] = []
    ctrl_naive_fav_items: list[tuple[dict[str, Any], float, bool, bool]] = []
    convergence_failures = 0

    prior_settled: list[dict[str, Any]] = []
    for d in dates:
        day_rows = by_date[d]
        first_day_tip_ms = min(int(r["tipoff_utc_s"]) * 1000 for r in day_rows)
        train_pool = [r for r in prior_settled if int(r["settled_utc_ms"]) <= first_day_tip_ms]

        if len(train_pool) >= min_train_games:
            m_ont, s_ont, w_ont, _, ok_ont = _standardize_and_fit_residual(
                train_pool, Q4_ONTOLOGY_FEATURE_KEYS, l2_lambda=l2_lambda, non_negative=True
            )
            m_ctrl, s_ctrl, w_ctrl, _, ok_ctrl = _standardize_and_fit_residual(
                train_pool, SCORE_ONLY_CONTROL_KEYS, l2_lambda=l2_lambda, non_negative=False
            )
            if not ok_ont or not ok_ctrl:
                convergence_failures += 1
            else:
                for r in day_rows:
                    q3_mid = float(r["q3_away_mid"])
                    p_ont, a_veto, h_veto = predict_q4_away_win_prob(
                        r["features"],
                        q3_mid,
                        feat_keys=Q4_ONTOLOGY_FEATURE_KEYS,
                        means=m_ont,
                        stds=s_ont,
                        weights=w_ont,
                    )
                    p_ctrl, _, _ = predict_q4_away_win_prob(
                        r["features"],
                        q3_mid,
                        feat_keys=SCORE_ONLY_CONTROL_KEYS,
                        means=m_ctrl,
                        stds=s_ctrl,
                        weights=w_ctrl,
                    )
                    pre_mid = float(r["pregame_away_mid"])
                    p_naive = 0.85 * q3_mid + 0.15 * pre_mid
                    y = 1.0 if r["winner_team"] == r["away_team"] else 0.0

                    oos_rows.append(r)
                    oos_q3_mkt.append(q3_mid)
                    oos_outcomes.append(y)
                    oos_ctrl_score_only.append(p_ctrl)
                    oos_ontology_l2.append(p_ont)

                    ontology_items.append((r, p_ont, a_veto, h_veto))
                    ctrl_score_items.append((r, p_ctrl, False, False))
                    ctrl_naive_fav_items.append((r, p_naive, False, False))

        prior_settled.extend(day_rows)

    close_trail_idx = [
        i
        for i, r in enumerate(oos_rows)
        if 1 <= abs(int(round(float(r["features"]["q3_score_diff"])))) <= 12
    ]

    forecast_benchmark = {
        "oos_all_q3_games": len(oos_rows),
        "convergence_failures": convergence_failures,
        "kalshi_q3_dead_ball_mid": _score_forecast_series(oos_q3_mkt, oos_q3_mkt, oos_outcomes),
        "control_score_elo_only_l2": _score_forecast_series(
            oos_ctrl_score_only, oos_q3_mkt, oos_outcomes
        ),
        "ontology_q4_subgraph_l2": _score_forecast_series(
            oos_ontology_l2, oos_q3_mkt, oos_outcomes
        ),
        "competitive_1_to_12pts_subset": {
            "n": len(close_trail_idx),
            "kalshi_q3_dead_ball_mid": _score_forecast_series(
                [oos_q3_mkt[i] for i in close_trail_idx],
                [oos_q3_mkt[i] for i in close_trail_idx],
                [oos_outcomes[i] for i in close_trail_idx],
            ),
            "control_score_elo_only_l2": _score_forecast_series(
                [oos_ctrl_score_only[i] for i in close_trail_idx],
                [oos_q3_mkt[i] for i in close_trail_idx],
                [oos_outcomes[i] for i in close_trail_idx],
            ),
            "ontology_q4_subgraph_l2": _score_forecast_series(
                [oos_ontology_l2[i] for i in close_trail_idx],
                [oos_q3_mkt[i] for i in close_trail_idx],
                [oos_outcomes[i] for i in close_trail_idx],
            ),
        },
    }

    taker_arms = {
        "control_naive_pregame_blend_trailing_150bps": _evaluate_q3_dead_ball_arms(
            ctrl_naive_fav_items,
            min_edge_prob=0.015,
            require_trailing=True,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            passive_maker=False,
        ),
        "control_score_elo_l2_trailing_150bps": _evaluate_q3_dead_ball_arms(
            ctrl_score_items,
            min_edge_prob=0.015,
            require_trailing=True,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            passive_maker=False,
        ),
        "ontology_q4_l2_trailing_150bps_poly_v2": _evaluate_q3_dead_ball_arms(
            ontology_items,
            min_edge_prob=0.015,
            require_trailing=True,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            passive_maker=False,
        ),
        "ontology_q4_l2_any_side_150bps_poly_v2": _evaluate_q3_dead_ball_arms(
            ontology_items,
            min_edge_prob=0.015,
            require_trailing=False,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            passive_maker=False,
        ),
    }

    maker_zero_fee_arms = {
        "control_naive_pregame_blend_trailing_100bps": _evaluate_q3_dead_ball_arms(
            ctrl_naive_fav_items,
            min_edge_prob=0.010,
            require_trailing=True,
            fee_rate=0.0,
            passive_maker=True,
        ),
        "control_score_elo_l2_trailing_100bps": _evaluate_q3_dead_ball_arms(
            ctrl_score_items,
            min_edge_prob=0.010,
            require_trailing=True,
            fee_rate=0.0,
            passive_maker=True,
        ),
        "ontology_q4_l2_trailing_100bps_zero_fee": _evaluate_q3_dead_ball_arms(
            ontology_items,
            min_edge_prob=0.010,
            require_trailing=True,
            fee_rate=0.0,
            passive_maker=True,
        ),
        "ontology_q4_l2_any_side_100bps_zero_fee": _evaluate_q3_dead_ball_arms(
            ontology_items,
            min_edge_prob=0.010,
            require_trailing=False,
            fee_rate=0.0,
            passive_maker=True,
        ),
    }

    full_means, full_stds, full_weights, chosen_lam, full_ok = _standardize_and_fit_residual(
        rows, Q4_ONTOLOGY_FEATURE_KEYS, l2_lambda=l2_lambda, non_negative=True
    )
    coef_table = {
        "intercept": 0.0,
        "selected_l2_lambda": chosen_lam,
        "features": {
            k: {
                "weight": round(full_weights[idx], 6) if full_ok else 0.0,
                "mean": round(full_means[k], 6),
                "std": round(full_stds[k], 6),
            }
            for idx, k in enumerate(Q4_ONTOLOGY_FEATURE_KEYS)
        },
    }

    ont_skill_all = forecast_benchmark["ontology_q4_subgraph_l2"]["brier_skill_vs_market"] or 0.0
    ctrl_skill_all = forecast_benchmark["control_score_elo_only_l2"]["brier_skill_vs_market"] or 0.0
    ont_beats_market_brier = bool(len(oos_rows) > 0 and ont_skill_all > 0.0)
    ont_beats_ctrl_brier = bool(len(oos_rows) > 0 and ont_skill_all > ctrl_skill_all)

    model_artifact_digest: str | None = None
    if artifact_out_path is not None and full_ok:
        art_body = {
            "schema_version": Q4_ONTOLOGY_MODEL_SCHEMA,
            "domain": "sports.nba.inplay_q3_q4_reversal",
            "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
            "trained_games": len(rows),
            "oos_evaluated_games": len(oos_rows),
            "date_range": [dates[0], dates[-1]],
            "dataset_sha256": dataset_sha256,
            "selected_l2_lambda": chosen_lam,
            "feature_keys": list(Q4_ONTOLOGY_FEATURE_KEYS),
            "coefficients": coef_table,
            "oos_brier_skill_vs_market": ont_skill_all,
            "oos_beats_market_brier": ont_beats_market_brier,
            "oos_beats_score_only_control": ont_beats_ctrl_brier,
        }
        model_artifact_digest = sha256_jcs_value(art_body)
        signed_artifact = {**art_body, "artifact_sha256": model_artifact_digest}
        artifact_out_path.parent.mkdir(parents=True, exist_ok=True)
        artifact_out_path.write_text(
            json.dumps(signed_artifact, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    body = {
        "schema_version": Q4_ONTOLOGY_REPORT_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "data_fidelity": Q4_ONTOLOGY_FIDELITY,
        "dataset_path": str(dataset_path),
        "dataset_sha256": dataset_sha256,
        "date_range": [dates[0], dates[-1]],
        "total_games": len(rows),
        "oos_games": len(oos_rows),
        "pit_violations": pit_violations,
        "selected_l2_lambda": chosen_lam,
        "full_sample_l2_coefficients": coef_table,
        "q3_dead_ball_forecast_benchmark": forecast_benchmark,
        "q3_dead_ball_real_ask_taker_arms": taker_arms,
        "q3_dead_ball_zero_fee_maker_arms": maker_zero_fee_arms,
        "ontology_beats_market_brier_oos": ont_beats_market_brier,
        "ontology_beats_score_control_brier_oos": ont_beats_ctrl_brier,
        "model_artifact_sha256": model_artifact_digest,
    }
    report_sha256 = sha256_jcs_value(body)
    return {**body, "report_sha256": report_sha256}
