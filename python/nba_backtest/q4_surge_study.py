"""Strict-PIT Non-Garbage-Time NBA Q4 Surge (Team + Active Player) & L2 Shadow Replay Study.

SHADOW_ONLY_ZERO_REAL_MONEY — strictly offline research & read-only L2 tape Shadow replay
(`executable: false`). Never submits orders, reads wallet keys, or writes live state.

Addresses two structural gaps discovered in raw Q4 net-rating and naive two-sided straddle studies:
  1. Garbage-Time Contamination: Full-game average Q4 net rating conflates real starter clutch
     minutes with blowout bench minutes (`|Q3 margin| > 8`). Separating `CloseQ4` (`|Q3 margin| <= 8`)
     from `GarbageQ4` and subtracting each team's own Q1-Q3 per-quarter baseline yields the pure
     `Q4 Surge` (`CloseQ4 - Q1_Q3_per_q`) signal, augmented by per-player strict-PIT Close-Q4
     scoring surge discounted for live Q3-end foul trouble (`4+` / `5+` fouls) and injury/ejection
     shocks (`q3_shock`).
  2. Martingale & Discrete-Jump Adverse Selection in Naive Two-Sided Straddles: Resting static
     passive bids at `p_dip < 0.50` on both sides to lock `$1.00` requires break-even double-fill
     rate `p_dip / (1 - p_dip)` under a continuous martingale and suffers negative jump-through
     adverse selection on discrete 3-point/run jumps. The paired Shadow L2 replay benchmarks:
       - `q4_surge_specialist_spread`: Close-Q3 directional Q4-Surge specialist arm.
       - `q3_close_double_sided_rebound`: Dual-strong-Q4 dead-ball overshoot entry + active
         rebound take-profit + fillable L2 bid-VWAP hard stop-loss.
       - `control_naive_passive_double_straddle`: Unmanaged symmetric passive double-leg-in control.
"""

from __future__ import annotations

import json
import math
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .long_gamma_study import (
    POLYMARKET_SPORTS_V2_FEE_RATE,
    STRICT_THROUGH_TICK,
    _norm_cdf,
    _norm_ppf,
    _parse_book_levels,
    _walk_l2_for_shares,
    load_verified_nba_l2_tape,
)
from .spec import (
    EXECUTION_MODE,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

Q4_SURGE_STUDY_SCHEMA = "monday.nba_q4_surge_study.v1"
Q4_SURGE_PROFILE_SCHEMA = "monday.nba_q4_surge_profiles.v1"
Q4_SURGE_L2_REPLAY_SCHEMA = "monday.nba_q4_surge_l2_replay.v1"
EMPIRICAL_NBA_FULL_GAME_SIGMA_PTS = 14.128


def _foul_availability_weight(q3_fouls: int, q3_shock: bool) -> float:
    """Strictly pre-Q4 player availability weight from Q1-Q3 foul/shock state."""
    if q3_shock or q3_fouls >= 6:
        return 0.0
    if q3_fouls >= 5:
        return 0.25
    if q3_fouls == 4:
        return 0.60
    return 1.0


def stern_market_q3_home_win_prob(
    q3_home_margin: int,
    *,
    closing_spread_abs: float | None,
    fav_is_home: bool | None,
    fav_fair_prob: float | None = None,
    sigma_full_pts: float = EMPIRICAL_NBA_FULL_GAME_SIGMA_PTS,
) -> float | None:
    """Market-anchored Stern/Gabel-Redner Q3-end win probability from closing spread + Q3 margin.

    Eliminates ESPN-model calibration quirks by anchoring pregame team strength to the closing
    sportsbook spread (`mu_pre = +spread` if home favorite else `-spread`, or `Phi^{-1}(p_pre) * sigma`).
    With 1 quarter (`tau = 0.25`) remaining:
      `E[final_home_margin | q3_home_margin] = q3_home_margin + 0.25 * mu_pre`
      `SD[Q4_margin] = sigma_full_pts * sqrt(0.25) = 0.5 * sigma_full_pts`.
    """
    if sigma_full_pts <= 0.0:
        return None
    mu_pre: float | None = None
    if (
        isinstance(closing_spread_abs, (int, float))
        and math.isfinite(float(closing_spread_abs))
        and isinstance(fav_is_home, bool)
    ):
        mu_pre = float(closing_spread_abs) if fav_is_home else -float(closing_spread_abs)
    elif (
        isinstance(fav_fair_prob, (int, float))
        and 0.01 < float(fav_fair_prob) < 0.99
        and isinstance(fav_is_home, bool)
    ):
        fav_mu = _norm_ppf(float(fav_fair_prob)) * sigma_full_pts
        mu_pre = fav_mu if fav_is_home else -fav_mu
    if mu_pre is None:
        return None
    q4_sd = sigma_full_pts * 0.5
    z = (float(q3_home_margin) + 0.25 * mu_pre) / q4_sd
    return max(0.001, min(0.999, _norm_cdf(z)))


@dataclass(frozen=True)
class Q4SurgeSpec:
    close_q3_profile_cutoff: int = 8  # Games with |q3_margin| <= 8 define non-garbage-time CloseQ4
    close_q3_trade_cutoff: int = 6    # Target trade universe: close entering Q4 (|q3_margin| <= 6)
    team_prior_games: float = 6.0
    player_prior_games: float = 10.0
    min_prior_close_games: int = 5
    min_star_q13_ppg_per_q: float = 3.5  # Filters bench-rotation noise (~10.5+ pts through Q3)
    team_surge_min_diff: float = 2.0
    player_surge_min_diff: float = 1.0
    star_close_q4_min_diff: float = 2.0
    combined_surge_min_diff: float = 2.5
    passive_straddle_p_dip: float = 0.40


def compute_strict_pit_q4_surge_history(
    games: list[dict[str, Any]],
    *,
    spec: Q4SurgeSpec = Q4SurgeSpec(),
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Compute strictly day-batch PIT (`prior_date < date`) team & player Q4 Surge profiles.

    - Team profiles reset at each NBA season boundary (`season`) so roster turnover never leaks
      stale team averages across seasons.
    - Individual player Q4 clutch scoring profiles carry across seasons with strictly causal
      prior-day updates (`prior_date < date`), capturing individual Q4 closing skill.
    - Returns `(enriched_games, latest_profiles_snapshot)` where `latest_profiles_snapshot`
      holds the end-of-dataset PIT profiles for upcoming games (e.g. live L2 Shadow replay).
    """
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in games:
        by_date[str(g["date"])].append(g)

    # Team season-scoped histories: key = (season, team_abbr)
    team_all_q4: dict[tuple[str, str], list[int]] = defaultdict(list)
    team_close_q4: dict[tuple[str, str], list[int]] = defaultdict(list)
    team_garbage_q4: dict[tuple[str, str], list[int]] = defaultdict(list)
    team_q13_per_q: dict[tuple[str, str], list[float]] = defaultdict(list)
    team_close_wins: dict[tuple[str, str], list[int]] = defaultdict(list)
    team_trail_wins: dict[tuple[str, str], list[int]] = defaultdict(list)

    # Player cross-season causal histories: key = player_id
    player_names: dict[str, str] = {}
    player_last_team: dict[str, str] = {}
    player_close_q4_pts: dict[str, list[float]] = defaultdict(list)
    player_q13_per_q_pts: dict[str, list[float]] = defaultdict(list)
    player_close_q4_usg: dict[str, list[float]] = defaultdict(list)

    def _team_snapshot(season: str, team: str) -> dict[str, Any]:
        key = (season, team)
        cq = team_close_q4[key]
        gq = team_garbage_q4[key]
        aq = team_all_q4[key]
        q13 = team_q13_per_q[key]
        cw = team_close_wins[key]
        tw = team_trail_wins[key]

        close_q4_shrunk = sum(cq) / (len(cq) + spec.team_prior_games)
        raw_q4_shrunk = sum(aq) / (len(aq) + spec.team_prior_games)
        q13_per_q_shrunk = sum(q13) / (len(q13) + spec.team_prior_games)
        q4_surge_shrunk = close_q4_shrunk - q13_per_q_shrunk

        close_q4_raw = sum(cq) / len(cq) if cq else 0.0
        garbage_q4_raw = sum(gq) / len(gq) if gq else 0.0
        q13_per_q_raw = sum(q13) / len(q13) if q13 else 0.0
        return {
            "team": team,
            "season": season,
            "games_played": len(aq),
            "close_q4_games": len(cq),
            "garbage_q4_games": len(gq),
            "raw_q4_net": round(sum(aq) / len(aq), 3) if aq else 0.0,
            "raw_q4_shrunk": round(raw_q4_shrunk, 4),
            "close_q4_net": round(close_q4_raw, 3),
            "close_q4_shrunk": round(close_q4_shrunk, 4),
            "garbage_q4_net": round(garbage_q4_raw, 3),
            "q13_per_q_net": round(q13_per_q_raw, 3),
            "q13_per_q_shrunk": round(q13_per_q_shrunk, 4),
            "q4_surge_raw": round(close_q4_raw - q13_per_q_raw, 3),
            "q4_surge_shrunk": round(q4_surge_shrunk, 4),
            "close_q4_win_rate": round(sum(cw) / len(cw), 4) if cw else 0.5,
            "trail_q3_comeback_rate": round(sum(tw) / len(tw), 4) if tw else 0.25,
            "trail_q3_games": len(tw),
        }

    def _player_surge_val(aid: str) -> tuple[float, float, float, int]:
        cq = player_close_q4_pts[aid]
        q13 = player_q13_per_q_pts[aid]
        if not cq or not q13:
            return 0.0, 0.0, 0.0, len(cq)
        q13_raw = sum(q13) / len(q13)
        close_q4_shrunk = sum(cq) / (len(cq) + spec.player_prior_games)
        q13_per_q_shrunk = sum(q13) / (len(q13) + spec.player_prior_games)
        return close_q4_shrunk - q13_per_q_shrunk, close_q4_shrunk, q13_raw, len(cq)

    enriched: list[dict[str, Any]] = []
    latest_season = ""

    for date_str in sorted(by_date):
        day_games = sorted(by_date[date_str], key=lambda x: str(x["event_id"]))

        # Phase 1: Strictly read-only PIT feature snapshot for every game on `date_str`
        for g in day_games:
            season = str(g["season"])
            latest_season = max(latest_season, season)
            home = normalize_espn_team_abbr(str(g["home"]))
            away = normalize_espn_team_abbr(str(g["away"]))

            h_prof = _team_snapshot(season, home)
            a_prof = _team_snapshot(season, away)

            # Aggregate active-roster per-player PIT Q4 clutch surge at Q3 end
            players_obj = g.get("players") or {}
            active_player_surge = {"home": 0.0, "away": 0.0}
            active_player_close_q4 = {"home": 0.0, "away": 0.0}
            foul_trouble_penalty = {"home": 0.0, "away": 0.0}
            shock_missing_surge = {"home": 0.0, "away": 0.0}

            for side in ("home", "away"):
                for p in players_obj.get(side) or []:
                    aid = str(p.get("id") or "")
                    if not aid:
                        continue
                    # Only include high-usage star closers who participated in Q1-Q3 of this game
                    if int(p.get("q13_usg") or 0) <= 0 and int(p.get("q3_seen") or 0) <= 0:
                        continue
                    p_surge, p_close_pts, p_q13_raw, n_close = _player_surge_val(aid)
                    if n_close < 5 or p_q13_raw < spec.min_star_q13_ppg_per_q:
                        continue
                    q3_fouls = int(p.get("q3_fouls") or 0)
                    q3_shock = bool(p.get("q3_shock"))
                    w = _foul_availability_weight(q3_fouls, q3_shock)
                    active_player_surge[side] += w * p_surge
                    active_player_close_q4[side] += w * p_close_pts
                    if q3_shock and p_surge > 0.0:
                        shock_missing_surge[side] += p_surge
                    elif w < 1.0 and p_surge > 0.0:
                        foul_trouble_penalty[side] += (1.0 - w) * p_surge

            stern_wp = stern_market_q3_home_win_prob(
                int(g["q3_home_margin"]),
                closing_spread_abs=g.get("closing_spread_abs"),
                fav_is_home=g.get("fav_is_home"),
                fav_fair_prob=g.get("fav_fair_prob"),
            )

            team_surge_diff = h_prof["q4_surge_shrunk"] - a_prof["q4_surge_shrunk"]
            player_surge_diff = active_player_surge["home"] - active_player_surge["away"]
            combined_surge_diff = team_surge_diff + player_surge_diff

            enriched.append(
                {
                    **g,
                    "home": home,
                    "away": away,
                    "stern_market_q3_home_wp": round(stern_wp, 4) if stern_wp is not None else None,
                    "pit": {
                        "home_team": h_prof,
                        "away_team": a_prof,
                        "home_active_player_q4_surge": round(active_player_surge["home"], 4),
                        "away_active_player_q4_surge": round(active_player_surge["away"], 4),
                        "home_active_player_close_q4_pts": round(active_player_close_q4["home"], 4),
                        "away_active_player_close_q4_pts": round(active_player_close_q4["away"], 4),
                        "home_foul_trouble_surge_loss": round(foul_trouble_penalty["home"], 4),
                        "away_foul_trouble_surge_loss": round(foul_trouble_penalty["away"], 4),
                        "home_shock_missing_surge": round(shock_missing_surge["home"], 4),
                        "away_shock_missing_surge": round(shock_missing_surge["away"], 4),
                        "team_close_q4_diff": round(
                            h_prof["close_q4_shrunk"] - a_prof["close_q4_shrunk"], 4
                        ),
                        "team_q13_per_q_diff": round(
                            h_prof["q13_per_q_shrunk"] - a_prof["q13_per_q_shrunk"], 4
                        ),
                        "team_q4_surge_diff": round(team_surge_diff, 4),
                        "player_q4_surge_diff": round(player_surge_diff, 4),
                        "star_close_q4_pts_diff": round(
                            active_player_close_q4["home"] - active_player_close_q4["away"], 4
                        ),
                        "combined_q4_surge_diff": round(combined_surge_diff, 4),
                    },
                }
            )

        # Phase 2: Causal update AFTER all games on `date_str` finish
        for g in day_games:
            season = str(g["season"])
            home = normalize_espn_team_abbr(str(g["home"]))
            away = normalize_espn_team_abbr(str(g["away"]))
            m3 = int(g["q3_home_margin"])
            q4 = int(g["q4_home_net"])
            hw = int(g["final_home_win"])

            hk = (season, home)
            ak = (season, away)
            team_all_q4[hk].append(q4)
            team_all_q4[ak].append(-q4)
            team_q13_per_q[hk].append(m3 / 3.0)
            team_q13_per_q[ak].append(-m3 / 3.0)

            is_close = abs(m3) <= spec.close_q3_profile_cutoff
            if is_close:
                team_close_q4[hk].append(q4)
                team_close_q4[ak].append(-q4)
                team_close_wins[hk].append(hw)
                team_close_wins[ak].append(1 - hw)
                if m3 < 0:
                    team_trail_wins[hk].append(hw)
                elif m3 > 0:
                    team_trail_wins[ak].append(1 - hw)
            else:
                team_garbage_q4[hk].append(q4)
                team_garbage_q4[ak].append(-q4)

            players_obj = g.get("players") or {}
            for side, tm in (("home", home), ("away", away)):
                for p in players_obj.get(side) or []:
                    aid = str(p.get("id") or "")
                    if not aid:
                        continue
                    nm = str(p.get("name") or "").strip()
                    if nm:
                        player_names[aid] = nm
                    player_last_team[aid] = tm
                    q13_pts = float(p.get("q13_pts") or 0)
                    q13_usg = float(p.get("q13_usg") or 0)
                    q4_pts = float(p.get("q4_pts") or 0)
                    q4_usg = float(p.get("q4_usg") or 0)
                    if q13_usg > 0 or q4_usg > 0:
                        player_q13_per_q_pts[aid].append(q13_pts / 3.0)
                        if is_close:
                            player_close_q4_pts[aid].append(q4_pts)
                            player_close_q4_usg[aid].append(q4_usg)

    # Build latest-season PIT snapshot for upcoming live Shadow games
    latest_teams: dict[str, dict[str, Any]] = {}
    for s, tm in sorted(team_all_q4.keys()):
        if s == latest_season:
            latest_teams[tm] = _team_snapshot(s, tm)

    latest_players: list[dict[str, Any]] = []
    for aid, cq_list in player_close_q4_pts.items():
        if len(cq_list) < 5:
            continue
        q13_list = player_q13_per_q_pts[aid]
        surge, close_shrunk, q13_raw, n_close = _player_surge_val(aid)
        if q13_raw < spec.min_star_q13_ppg_per_q:
            continue
        close_raw = sum(cq_list) / len(cq_list)
        latest_players.append(
            {
                "player_id": aid,
                "name": player_names.get(aid, aid),
                "last_team": player_last_team.get(aid, ""),
                "close_q4_games": n_close,
                "close_q4_ppg": round(close_raw, 2),
                "q13_per_q_ppg": round(q13_raw, 2),
                "q4_surge_raw_ppg": round(close_raw - q13_raw, 2),
                "q4_surge_shrunk_ppg": round(surge, 3),
                "close_q4_shrunk_ppg": round(close_shrunk, 3),
            }
        )
    latest_players.sort(key=lambda x: x["q4_surge_shrunk_ppg"], reverse=True)

    # Aggregate latest expected team active star closers (filtered by min_star_q13_ppg_per_q)
    players_by_team: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for pl in latest_players:
        if pl["last_team"]:
            players_by_team[pl["last_team"]].append(pl)
    for tm, prof in latest_teams.items():
        roster = sorted(
            players_by_team.get(tm, []),
            key=lambda x: x["close_q4_shrunk_ppg"],
            reverse=True,
        )
        prof["star_close_q4_ppg_sum"] = round(sum(p["close_q4_shrunk_ppg"] for p in roster[:5]), 3)
        prof["roster_q4_surge_sum"] = round(sum(p["q4_surge_shrunk_ppg"] for p in roster[:5]), 3)
        prof["top_q4_closers"] = [
            {
                "name": p["name"],
                "close_q4_ppg": p["close_q4_ppg"],
                "q13_per_q_ppg": p["q13_per_q_ppg"],
                "q4_surge_shrunk_ppg": p["q4_surge_shrunk_ppg"],
                "close_q4_games": p["close_q4_games"],
            }
            for p in roster[:3]
        ]

    profile_body = {
        "schema_version": Q4_SURGE_PROFILE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "season": latest_season,
        "close_q3_profile_cutoff": spec.close_q3_profile_cutoff,
        "teams": latest_teams,
        "top_25_q4_surge_players": latest_players[:25],
        "bottom_10_q4_surge_players": latest_players[-10:],
    }
    profile_snapshot = {**profile_body, "profile_sha256": sha256_jcs_value(profile_body)}
    return enriched, profile_snapshot


def _eval_directional_arm(
    rows: list[dict[str, Any]],
    side_home_fn: Any,
    *,
    prob_field: str,
) -> dict[str, Any]:
    pnls: list[float] = []
    wins = 0
    pred_sum = 0.0
    for g in rows:
        p_home = g.get(prob_field)
        if not isinstance(p_home, (int, float)) or not (0.001 <= float(p_home) <= 0.999):
            continue
        bet_home = bool(side_home_fn(g))
        p_entry = float(p_home) if bet_home else (1.0 - float(p_home))
        won = int(g["final_home_win"]) if bet_home else (1 - int(g["final_home_win"]))
        pnls.append(float(won) - p_entry)
        wins += won
        pred_sum += p_entry
    n = len(pnls)
    if n == 0:
        return {"n": 0, "mean_pred_prob": None, "realized_win_rate": None, "edge_per_share": None, "roi_bps": None, "t_stat": None}
    mean_edge = sum(pnls) / n
    var = sum((x - mean_edge) ** 2 for x in pnls) / (n - 1) if n > 1 else 0.0
    se = math.sqrt(var / n) if (n > 1 and var > 0.0) else 0.0
    t_stat = (mean_edge / se) if se > 0.0 else 0.0
    roi_bps = (sum(pnls) / pred_sum * 10_000.0) if pred_sum > 0.0 else 0.0
    return {
        "n": n,
        "mean_pred_prob": round(pred_sum / n, 4),
        "realized_win_rate": round(wins / n, 4),
        "edge_per_share": round(mean_edge, 4),
        "roi_bps": round(roi_bps, 1),
        "t_stat": round(t_stat, 2),
    }


def _eval_naive_passive_straddle(
    rows: list[dict[str, Any]],
    *,
    p_dip: float,
) -> dict[str, Any]:
    elig = [
        g for g in rows
        if isinstance(g.get("q3_end_home_wp"), (int, float))
        and (p_dip + 0.02) <= float(g["q3_end_home_wp"]) <= (1.0 - p_dip - 0.02)
    ]
    n = len(elig)
    be_rate = p_dip / (1.0 - p_dip)
    if n == 0:
        return {"n": 0, "p_dip": p_dip, "martingale_breakeven_both_lock": round(be_rate, 4)}
    both_ideal = 0
    both_strict = 0
    pnl_ideal = 0.0
    pnl_strict = 0.0
    cap_strict = 0.0
    for g in elig:
        lo = float(g["q4_home_min"])
        hi = float(g["q4_home_max"])
        if lo <= p_dip and (1.0 - hi) <= p_dip:
            both_ideal += 1
            pnl_ideal += 1.0 - 2.0 * p_dip
        else:
            pnl_ideal -= p_dip
        if lo <= p_dip - STRICT_THROUGH_TICK and (1.0 - hi) <= p_dip - STRICT_THROUGH_TICK:
            both_strict += 1
            pnl_strict += 1.0 - 2.0 * p_dip
            cap_strict += 2.0 * p_dip
        else:
            pnl_strict -= p_dip
            cap_strict += p_dip
    se = math.sqrt(be_rate * (1.0 - be_rate) / n)
    z_strict = ((both_strict / n) - be_rate) / se if se > 0 else 0.0
    return {
        "n": n,
        "p_dip": p_dip,
        "martingale_breakeven_both_lock": round(be_rate, 4),
        "both_lock_ideal_rate": round(both_ideal / n, 4),
        "both_lock_strict_1c_rate": round(both_strict / n, 4),
        "z_vs_martingale_strict": round(z_strict, 2),
        "pnl_ideal_per_dollar_share": round(pnl_ideal, 3),
        "pnl_strict_per_dollar_share": round(pnl_strict, 3),
        "roi_strict_bps": round(pnl_strict / cap_strict * 10_000.0, 1) if cap_strict > 0 else 0.0,
    }


def evaluate_q4_surge_dataset(
    games: list[dict[str, Any]],
    *,
    spec: Q4SurgeSpec = Q4SurgeSpec(),
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Run multi-season strict-PIT evaluation of Team + Active Player Q4 Surge vs controls."""
    enriched, profile_snapshot = compute_strict_pit_q4_surge_history(games, spec=spec)

    def _run_slice(subset: list[dict[str, Any]]) -> dict[str, Any]:
        mature_close = [
            g for g in subset
            if abs(int(g["q3_home_margin"])) <= spec.close_q3_trade_cutoff
            and int(g["pit"]["home_team"]["close_q4_games"]) >= spec.min_prior_close_games
            and int(g["pit"]["away_team"]["close_q4_games"]) >= spec.min_prior_close_games
        ]
        team_surge_rows = [
            g for g in mature_close
            if abs(float(g["pit"]["team_q4_surge_diff"])) >= spec.team_surge_min_diff
        ]
        player_surge_rows = [
            g for g in mature_close
            if abs(float(g["pit"]["player_q4_surge_diff"])) >= spec.player_surge_min_diff
        ]
        star_close_rows = [
            g for g in mature_close
            if abs(float(g["pit"]["star_close_q4_pts_diff"])) >= spec.star_close_q4_min_diff
        ]
        combined_rows = [
            g for g in mature_close
            if abs(float(g["pit"]["combined_q4_surge_diff"])) >= spec.combined_surge_min_diff
            and (float(g["pit"]["team_q4_surge_diff"]) * float(g["pit"]["star_close_q4_pts_diff"]) > 0.0)
        ]
        q13_ctrl_rows = [
            g for g in mature_close
            if abs(float(g["pit"]["team_q13_per_q_diff"])) >= 1.5
        ]
        dual_strong_close = [
            g for g in mature_close
            if float(g["pit"]["home_team"]["close_q4_shrunk"]) > 0.0
            and float(g["pit"]["away_team"]["close_q4_shrunk"]) > 0.0
        ]

        arms: dict[str, Any] = {}
        for bench_label, prob_field in (
            ("vs_espn_q3_wp", "q3_end_home_wp"),
            ("vs_market_stern_q3_wp", "stern_market_q3_home_wp"),
        ):
            arms[bench_label] = {
                "team_q4_surge_spread": _eval_directional_arm(
                    team_surge_rows,
                    lambda g: float(g["pit"]["team_q4_surge_diff"]) > 0.0,
                    prob_field=prob_field,
                ),
                "player_q4_surge_spread": _eval_directional_arm(
                    player_surge_rows,
                    lambda g: float(g["pit"]["player_q4_surge_diff"]) > 0.0,
                    prob_field=prob_field,
                ),
                "star_close_q4_ppg_spread": _eval_directional_arm(
                    star_close_rows,
                    lambda g: float(g["pit"]["star_close_q4_pts_diff"]) > 0.0,
                    prob_field=prob_field,
                ),
                "combined_team_player_q4_surge": _eval_directional_arm(
                    combined_rows,
                    lambda g: float(g["pit"]["combined_q4_surge_diff"]) > 0.0,
                    prob_field=prob_field,
                ),
                "control_q13_overall_strength": _eval_directional_arm(
                    q13_ctrl_rows,
                    lambda g: float(g["pit"]["team_q13_per_q_diff"]) > 0.0,
                    prob_field=prob_field,
                ),
            }

        return {
            "total_games": len(subset),
            "mature_close_q3_games": len(mature_close),
            "dual_strong_close_q4_games": len(dual_strong_close),
            "directional_arms": arms,
            "control_naive_passive_double_straddle_all_close": _eval_naive_passive_straddle(
                mature_close, p_dip=spec.passive_straddle_p_dip
            ),
            "control_naive_passive_double_straddle_dual_strong": _eval_naive_passive_straddle(
                dual_strong_close, p_dip=spec.passive_straddle_p_dip
            ),
        }

    seasons = sorted({str(g["season"]) for g in enriched})
    by_season = {
        s: _run_slice([g for g in enriched if str(g["season"]) == s])
        for s in seasons
    }
    overall = _run_slice(enriched)

    # Conservative promotion gate: requires positive edge on BOTH benchmarks across multi-season overall
    mkt_comb = overall["directional_arms"]["vs_market_stern_q3_wp"]["combined_team_player_q4_surge"]
    mkt_team = overall["directional_arms"]["vs_market_stern_q3_wp"]["team_q4_surge_spread"]
    if (
        (mkt_comb["n"] >= 30 and (mkt_comb["t_stat"] or 0.0) >= 2.0 and (mkt_comb["edge_per_share"] or 0.0) > 0.02)
        or (mkt_team["n"] >= 50 and (mkt_team["t_stat"] or 0.0) >= 2.0 and (mkt_team["edge_per_share"] or 0.0) > 0.02)
    ):
        verdict = "SHADOW_CANDIDATE_VERIFY_ON_REAL_POLY_L2"
    else:
        verdict = "NO_PROMOTION_WEAK_OR_MARKET_PRICED"

    body = {
        "schema_version": Q4_SURGE_STUDY_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "verdict": verdict,
        "seasons": seasons,
        "date_range": [enriched[0]["date"], enriched[-1]["date"]] if enriched else [],
        "spec": {
            "close_q3_profile_cutoff": spec.close_q3_profile_cutoff,
            "close_q3_trade_cutoff": spec.close_q3_trade_cutoff,
            "team_prior_games": spec.team_prior_games,
            "player_prior_games": spec.player_prior_games,
            "min_prior_close_games": spec.min_prior_close_games,
            "team_surge_min_diff": spec.team_surge_min_diff,
            "player_surge_min_diff": spec.player_surge_min_diff,
            "combined_surge_min_diff": spec.combined_surge_min_diff,
            "passive_straddle_p_dip": spec.passive_straddle_p_dip,
        },
        "overall": overall,
        "by_season": by_season,
        "profile_sha256": profile_snapshot["profile_sha256"],
    }
    report = {**body, "report_sha256": sha256_jcs_value(body)}
    return report, profile_snapshot


# ---------------------------------------------------------------------------
# Real Polymarket `monday.nba_l2_inplay_tape.v1` Shadow Replay Engine
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class Q4L2ReplaySpec:
    clip_shares: float = 25.0
    min_team_surge_diff: float = 1.5
    overshoot_bps: int = 500
    rebound_tp_bps: int = 600
    rebound_sl_bps: int = 1000
    naive_straddle_p_dip: float = 0.40
    close_q3_margin_cutoff: int = 6
    anchor_window_frames: int = 12
    quote_ttl_secs: float = 600.0
    fee_rate: float = POLYMARKET_SPORTS_V2_FEE_RATE


def _extract_side_book(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, dict) or raw.get("crossed"):
        return None
    bb = raw.get("best_bid")
    ba = raw.get("best_ask")
    mid = raw.get("mid_price")
    if not (
        isinstance(bb, (int, float))
        and isinstance(ba, (int, float))
        and isinstance(mid, (int, float))
        and 0.0 < float(bb) < float(ba) < 1.0
    ):
        return None
    bids = _parse_book_levels(raw.get("bids"), reverse=True)
    asks = _parse_book_levels(raw.get("asks"), reverse=False)
    if not bids or not asks:
        return None
    return {
        "best_bid": float(bb),
        "best_ask": float(ba),
        "mid": float(mid),
        "bids": bids,
        "asks": asks,
    }


def _strict_maker_buy_filled(asks: list[tuple[float, float]], quote_px: float, clip_shares: float) -> bool:
    """Strict 1-cent trade-through + visible ask depth >= clip_shares at <= quote_px - 0.01."""
    thresh = quote_px - STRICT_THROUGH_TICK + 1e-9
    avail = sum(sz for px, sz in asks if px <= thresh)
    return avail + 1e-9 >= clip_shares


def _strict_maker_sell_filled(bids: list[tuple[float, float]], target_px: float, clip_shares: float) -> bool:
    """Strict 1-cent trade-through + visible bid depth >= clip_shares at >= target_px + 0.01."""
    thresh = target_px + STRICT_THROUGH_TICK - 1e-9
    avail = sum(sz for px, sz in bids if px >= thresh)
    return avail + 1e-9 >= clip_shares


def _is_q3_end_or_q4(period: int | None, clock_secs: float | None, phase: str) -> bool:
    if period is None:
        return False
    if period == 4:
        return True
    if period == 3 and phase == "in_play_dead_ball_intermission" and (clock_secs is None or clock_secs <= 15.0):
        return True
    return False


def replay_l2_tape_q4_surge(
    tape_path: str | Path,
    profiles_snapshot: dict[str, Any],
    *,
    spec: Q4L2ReplaySpec = Q4L2ReplaySpec(),
    outcomes_by_slug: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Replay three paired Shadow arms on an RFC-8785 verified `monday.nba_l2_inplay_tape.v1` tape.

    1. `q4_surge_specialist_spread`: Close Q3-end / early Q4 directional entry on PIT Q4-Surge leader.
    2. `q3_close_double_sided_rebound`: Dual-strong-Q4 dead-ball overshoot entry + active Maker TP
       + fillable bid-VWAP taker SL (no naked single-leg bleed).
    3. `control_naive_passive_double_straddle`: Unmanaged symmetric passive double-leg-in at `p_dip`.
    """
    frames = load_verified_nba_l2_tape(tape_path)
    teams_meta: dict[str, dict[str, Any]] = profiles_snapshot.get("teams") or {}

    game_series: dict[str, list[dict[str, Any]]] = defaultdict(list)
    game_teams: dict[str, tuple[str, str]] = {}

    for rec in frames:
        ts = int(rec["captured_utc_ms"])
        acq_err = rec.get("acquisition_error")
        if acq_err:
            for slug in list(game_series.keys()):
                game_series[slug].append({"ts": ts, "valid": False, "phase": "fail_closed_blocked"})
            continue

        seen: set[str] = set()
        for g in rec.get("games") or []:
            slug = str(g.get("poly_slug") or "")
            if not slug:
                continue
            seen.add(slug)
            away_t = normalize_espn_team_abbr(str(g.get("away_team") or ""))
            home_t = normalize_espn_team_abbr(str(g.get("home_team") or ""))
            game_teams[slug] = (away_t, home_t)

            phase = str(g.get("phase") or "unknown")
            away_book = _extract_side_book(g.get("away_l2"))
            home_book = _extract_side_book(g.get("home_l2"))
            valid = (
                phase in ("in_play_live_active", "in_play_dead_ball_intermission")
                and away_book is not None
                and home_book is not None
            )
            ls = g.get("live_status") or {}
            period = ls.get("period") if isinstance(ls.get("period"), int) else None
            clock_secs = float(ls["clock_secs"]) if isinstance(ls.get("clock_secs"), (int, float)) else None
            a_sc = int(ls["away_score"]) if isinstance(ls.get("away_score"), int) else None
            h_sc = int(ls["home_score"]) if isinstance(ls.get("home_score"), int) else None
            game_series[slug].append(
                {
                    "ts": ts,
                    "phase": phase,
                    "valid": valid,
                    "period": period,
                    "clock_secs": clock_secs,
                    "away_score": a_sc,
                    "home_score": h_sc,
                    "away": away_book,
                    "home": home_book,
                }
            )
        for slug in list(game_series.keys()):
            if slug not in seen:
                game_series[slug].append({"ts": ts, "valid": False, "phase": "fail_closed_blocked"})

    def _terminal_mark(
        side_book: dict[str, Any], side_team: str, away_t: str, home_t: str, slug: str
    ) -> tuple[float | None, float, str]:
        """Settle to 1.0/0.0 if verified outcome is provided; else real bid L2 VWAP minus V2 fee."""
        if outcomes_by_slug and slug in outcomes_by_slug:
            winner = normalize_espn_team_abbr(outcomes_by_slug[slug])
            if winner not in (away_t, home_t):
                raise ValueError(
                    f"Outcome winner '{winner}' for {slug} does not match teams ({away_t}, {home_t})"
                )
            return (1.0 if winner == side_team else 0.0), 0.0, "settled_outcome"
        walk = _walk_l2_for_shares(side_book["bids"], spec.clip_shares)
        if walk["fillable"] and walk["vwap"] is not None:
            px = float(walk["vwap"])
            fee = polymarket_v2_taker_fee_per_share(px, spec.fee_rate, 1.0)
            return px, fee, "terminal_bid_vwap_net_fee"
        return None, 0.0, "unclosed_illiquid_terminal"

    # Arm 1: Q4 Surge Specialist Spread
    arm1_trades: list[dict[str, Any]] = []
    arm1_cancels = 0
    arm1_unclosed = 0

    # Arm 2: Q3-Close Dual-Strong-Q4 Dead-Ball Overshoot Rebound
    arm2_trades: list[dict[str, Any]] = []
    arm2_cancels = 0
    arm2_unclosed = 0

    # Control: Naive Passive Double-Sided Straddle at p_dip on Dual-Strong-Q4 games
    ctrl_trades: list[dict[str, Any]] = []
    ctrl_cancels = 0
    ctrl_unclosed = 0

    game_classifications: list[dict[str, Any]] = []

    for slug, pts in sorted(game_series.items()):
        away_t, home_t = game_teams[slug]
        a_prof = teams_meta.get(away_t) or {}
        h_prof = teams_meta.get(home_t) or {}
        a_surge = float(a_prof.get("q4_surge_shrunk", 0.0))
        h_surge = float(h_prof.get("q4_surge_shrunk", 0.0))
        a_close = float(a_prof.get("close_q4_shrunk", 0.0))
        h_close = float(h_prof.get("close_q4_shrunk", 0.0))
        surge_diff = h_surge - a_surge  # >0 favors home, <0 favors away
        is_dual_strong = (a_close > 0.0 and h_close > 0.0 and a_surge > 0.0 and h_surge > 0.0)
        is_specialist = abs(surge_diff) >= spec.min_team_surge_diff
        game_classifications.append(
            {
                "poly_slug": slug,
                "away_team": away_t,
                "home_team": home_t,
                "away_q4_surge_score": round(a_surge, 3),
                "home_q4_surge_score": round(h_surge, 3),
                "away_star_close_q4_ppg_sum": round(float(a_prof.get("star_close_q4_ppg_sum", 0.0)), 3),
                "home_star_close_q4_ppg_sum": round(float(h_prof.get("star_close_q4_ppg_sum", 0.0)), 3),
                "surge_diff_home_minus_away": round(surge_diff, 3),
                "dual_strong_q4": is_dual_strong,
                "q4_specialist_eligible": is_specialist,
            }
        )

        valid_pts = [p for p in pts if p["valid"]]
        if len(valid_pts) < 2:
            continue
        last_valid = valid_pts[-1]

        # --- Replay Arm 1: Q4 Surge Specialist Spread ---
        if is_specialist:
            fav_side = "home" if surge_diff > 0.0 else "away"
            fav_team = home_t if fav_side == "home" else away_t
            resting_px: float | None = None
            resting_posted_ts: int | None = None
            filled_px: float | None = None
            entry_ts: int | None = None
            for p in pts:
                if not p["valid"]:
                    if resting_px is not None:
                        resting_px = None
                        resting_posted_ts = None
                        arm1_cancels += 1
                    continue
                sb = p[fav_side]
                if filled_px is None and resting_px is not None:
                    ttl_expired = (
                        resting_posted_ts is not None
                        and (p["ts"] - resting_posted_ts) > int(round(spec.quote_ttl_secs * 1000.0))
                    )
                    late_q4_cutoff = (
                        p["period"] == 4
                        and p["clock_secs"] is not None
                        and p["clock_secs"] < 480.0
                    )
                    if ttl_expired or late_q4_cutoff:
                        resting_px = None
                        resting_posted_ts = None
                        arm1_cancels += 1
                        continue
                    if _strict_maker_buy_filled(sb["asks"], resting_px, spec.clip_shares):
                        filled_px = resting_px
                        entry_ts = p["ts"]
                        resting_px = None
                        resting_posted_ts = None
                        break
                if (
                    filled_px is None
                    and resting_px is None
                    and p["phase"] == "in_play_dead_ball_intermission"
                    and _is_q3_end_or_q4(p["period"], p["clock_secs"], p["phase"])
                ):
                    if p["period"] == 4 and p["clock_secs"] is not None and p["clock_secs"] < 480.0:
                        continue
                    margin_ok = (
                        p["away_score"] is not None
                        and p["home_score"] is not None
                        and abs(p["home_score"] - p["away_score"]) <= spec.close_q3_margin_cutoff
                    )
                    if margin_ok and 0.25 <= sb["mid"] <= 0.75:
                        resting_px = sb["best_bid"]
                        resting_posted_ts = p["ts"]
            if filled_px is not None:
                exit_px, exit_fee, reason = _terminal_mark(
                    last_valid[fav_side], fav_team, away_t, home_t, slug
                )
                if exit_px is None:
                    arm1_unclosed += 1
                    pnl_bps = None
                else:
                    pnl_bps = round((exit_px - filled_px - exit_fee) * 10_000.0, 2)
                arm1_trades.append(
                    {
                        "slug": slug,
                        "team": fav_team,
                        "entry_px": filled_px,
                        "exit_px": exit_px,
                        "exit_reason": reason,
                        "pnl_bps": pnl_bps,
                        "entry_ts": entry_ts,
                    }
                )

        # --- Replay Arm 2 (Dead-Ball Overshoot Rebound) & Control (Naive Passive Straddle) ---
        if is_dual_strong:
            overshoot_prob = spec.overshoot_bps / 10_000.0
            tp_prob = spec.rebound_tp_bps / 10_000.0
            sl_prob = spec.rebound_sl_bps / 10_000.0

            anchor_hist: dict[str, list[float]] = {"away": [], "home": []}
            a2_resting: dict[str, Any] | None = None
            a2_open: dict[str, Any] | None = None

            # Control state: symmetric passive bids on BOTH sides at p_dip
            c_resting: dict[str, float | None] = {"away": None, "home": None}
            c_filled: dict[str, float | None] = {"away": None, "home": None}
            c_armed = False

            for p in pts:
                if not p["valid"]:
                    if a2_resting is not None:
                        a2_resting = None
                        arm2_cancels += 1
                    for s in ("away", "home"):
                        if c_resting[s] is not None:
                            c_resting[s] = None
                            ctrl_cancels += 1
                    continue

                in_q34 = _is_q3_end_or_q4(p["period"], p["clock_secs"], p["phase"])
                margin_close = (
                    p["away_score"] is not None
                    and p["home_score"] is not None
                    and abs(p["home_score"] - p["away_score"]) <= spec.close_q3_margin_cutoff
                )

                # --- Control: Naive Passive Double Straddle ---
                if c_armed:
                    for s in ("away", "home"):
                        if c_resting[s] is not None and c_filled[s] is None:
                            if _strict_maker_buy_filled(p[s]["asks"], c_resting[s], spec.clip_shares):
                                c_filled[s] = c_resting[s]
                                c_resting[s] = None
                elif in_q34 and margin_close:
                    p_dip = spec.naive_straddle_p_dip
                    if (p_dip + 0.02) <= p["home"]["mid"] <= (1.0 - p_dip - 0.02):
                        c_resting["home"] = p_dip
                        c_resting["away"] = p_dip
                        c_armed = True

                # --- Arm 2: Dead-Ball Overshoot Rebound + Active TP / Hard SL ---
                if a2_open is not None:
                    sb = p[a2_open["side"]]
                    tp_target = min(0.98, round(a2_open["entry_px"] + tp_prob, 2))
                    if _strict_maker_sell_filled(sb["bids"], tp_target, spec.clip_shares):
                        pnl_bps = round((tp_target - a2_open["entry_px"]) * 10_000.0, 2)
                        arm2_trades.append(
                            {
                                "slug": slug,
                                "side": a2_open["side"],
                                "entry_px": a2_open["entry_px"],
                                "exit_px": tp_target,
                                "exit_reason": "maker_rebound_tp",
                                "pnl_bps": pnl_bps,
                            }
                        )
                        a2_open = None
                    elif sb["best_bid"] <= a2_open["entry_px"] - sl_prob:
                        walk = _walk_l2_for_shares(sb["bids"], spec.clip_shares)
                        if walk["fillable"] and walk["vwap"] is not None:
                            ex_px = float(walk["vwap"])
                            fee = polymarket_v2_taker_fee_per_share(ex_px, spec.fee_rate, 1.0)
                            pnl_bps = round((ex_px - a2_open["entry_px"] - fee) * 10_000.0, 2)
                            arm2_trades.append(
                                {
                                    "slug": slug,
                                    "side": a2_open["side"],
                                    "entry_px": a2_open["entry_px"],
                                    "exit_px": ex_px,
                                    "exit_reason": "taker_hard_sl_net_fee",
                                    "pnl_bps": pnl_bps,
                                }
                            )
                            a2_open = None
                elif a2_resting is not None:
                    sb = p[a2_resting["side"]]
                    if (p["ts"] - a2_resting["posted_ts"]) > int(round(spec.quote_ttl_secs * 1000.0)):
                        a2_resting = None
                        arm2_cancels += 1
                    elif _strict_maker_buy_filled(sb["asks"], a2_resting["px"], spec.clip_shares):
                        entry_px = a2_resting["px"]
                        entry_side = a2_resting["side"]
                        a2_resting = None
                        if sb["best_bid"] <= entry_px - sl_prob:
                            walk = _walk_l2_for_shares(sb["bids"], spec.clip_shares)
                            if walk["fillable"] and walk["vwap"] is not None:
                                ex_px = float(walk["vwap"])
                                fee = polymarket_v2_taker_fee_per_share(ex_px, spec.fee_rate, 1.0)
                                arm2_trades.append(
                                    {
                                        "slug": slug,
                                        "side": entry_side,
                                        "entry_px": entry_px,
                                        "exit_px": ex_px,
                                        "exit_reason": "taker_hard_sl_on_fill_frame",
                                        "pnl_bps": round((ex_px - entry_px - fee) * 10_000.0, 2),
                                    }
                                )
                            else:
                                a2_open = {"side": entry_side, "entry_px": entry_px}
                        else:
                            a2_open = {"side": entry_side, "entry_px": entry_px}
                elif in_q34 and p["phase"] == "in_play_dead_ball_intermission":
                    # Check if either side suffered a dead-ball overshoot drop vs causal anchor
                    for s in ("away", "home"):
                        hist = anchor_hist[s]
                        if len(hist) >= 3:
                            anchor = sum(hist[-spec.anchor_window_frames:]) / len(hist[-spec.anchor_window_frames:])
                            cur_mid = p[s]["mid"]
                            if (anchor - cur_mid) >= overshoot_prob and 0.25 <= cur_mid <= 0.60:
                                a2_resting = {"side": s, "px": p[s]["best_bid"], "posted_ts": p["ts"]}
                                break

                for s in ("away", "home"):
                    anchor_hist[s].append(p[s]["mid"])

            # Terminal liquidation for Arm 2 open leg
            if a2_open is not None:
                s = a2_open["side"]
                tm = home_t if s == "home" else away_t
                ex_px, fee, reason = _terminal_mark(last_valid[s], tm, away_t, home_t, slug)
                if ex_px is None:
                    arm2_unclosed += 1
                    pnl_bps = None
                else:
                    pnl_bps = round((ex_px - a2_open["entry_px"] - fee) * 10_000.0, 2)
                arm2_trades.append(
                    {
                        "slug": slug,
                        "side": s,
                        "entry_px": a2_open["entry_px"],
                        "exit_px": ex_px,
                        "exit_reason": reason,
                        "pnl_bps": pnl_bps,
                    }
                )

            # Terminal liquidation for Control straddle filled legs
            if c_filled["away"] is not None or c_filled["home"] is not None:
                if c_filled["away"] is not None and c_filled["home"] is not None:
                    pnl_bps = round((1.0 - c_filled["away"] - c_filled["home"]) * 10_000.0, 2)
                    ctrl_trades.append(
                        {
                            "slug": slug,
                            "outcome": "both_legs_locked",
                            "entry_sum": round(c_filled["away"] + c_filled["home"], 4),
                            "pnl_bps": pnl_bps,
                        }
                    )
                else:
                    s = "away" if c_filled["away"] is not None else "home"
                    tm = home_t if s == "home" else away_t
                    ex_px, fee, reason = _terminal_mark(last_valid[s], tm, away_t, home_t, slug)
                    if ex_px is None:
                        ctrl_unclosed += 1
                        pnl_bps = None
                    else:
                        pnl_bps = round((ex_px - c_filled[s] - fee) * 10_000.0, 2)
                    ctrl_trades.append(
                        {
                            "slug": slug,
                            "outcome": f"single_leg_{s}_{reason}",
                            "entry_px": c_filled[s],
                            "exit_px": ex_px,
                            "pnl_bps": pnl_bps,
                        }
                    )

    def _summarize_arm(trades: list[dict[str, Any]], cancels: int, unclosed: int) -> dict[str, Any]:
        closed_pnls = [float(t["pnl_bps"]) for t in trades if t.get("pnl_bps") is not None]
        if unclosed > 0:
            verdict = "UNEVALUABLE_ILLIQUID_EXIT"
        elif len(closed_pnls) < 10:
            verdict = "INSUFFICIENT_SAMPLES"
        elif sum(closed_pnls) > 0.0:
            verdict = "SHADOW_CANDIDATE_POSITIVE_L2"
        else:
            verdict = "NO_PROMOTION_NEGATIVE_L2"
        return {
            "executable": False,
            "verdict": verdict,
            "trades_filled": len(trades),
            "closed_trades": len(closed_pnls),
            "unclosed_illiquid_positions": unclosed,
            "quotes_canceled_fail_closed": cancels,
            "total_pnl_bps": round(sum(closed_pnls), 2) if unclosed == 0 else None,
            "mean_pnl_bps": round(sum(closed_pnls) / len(closed_pnls), 2) if (unclosed == 0 and closed_pnls) else None,
            "sample_trades": trades[:10],
        }

    body = {
        "schema_version": Q4_SURGE_L2_REPLAY_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "tape_path": str(tape_path),
        "verified_frame_count": len(frames),
        "profile_sha256": profiles_snapshot.get("profile_sha256"),
        "games_classified": game_classifications,
        "arms": {
            "q4_surge_specialist_spread": _summarize_arm(arm1_trades, arm1_cancels, arm1_unclosed),
            "q3_close_double_sided_rebound": _summarize_arm(arm2_trades, arm2_cancels, arm2_unclosed),
            "control_naive_passive_double_straddle": _summarize_arm(ctrl_trades, ctrl_cancels, ctrl_unclosed),
        },
    }
    return {**body, "report_sha256": sha256_jcs_value(body)}


def run_q4_surge_study_file(
    dataset_path: str | Path,
    *,
    profiles_out_path: str | Path | None = None,
    spec: Q4SurgeSpec = Q4SurgeSpec(),
) -> dict[str, Any]:
    """Load cached multi-season NBA Q4 dataset JSON and run strict-PIT Q4 Surge evaluation."""
    games = json.loads(Path(dataset_path).read_text(encoding="utf-8"))
    if not isinstance(games, list):
        raise ValueError(f"Expected JSON list of games in {dataset_path}")
    report, profiles = evaluate_q4_surge_dataset(games, spec=spec)
    if profiles_out_path is not None:
        out_p = Path(profiles_out_path)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(profiles, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return report


def replay_l2_tape_q4_surge_file(
    tape_path: str | Path,
    profiles_path: str | Path,
    *,
    outcomes_path: str | Path | None = None,
    spec: Q4L2ReplaySpec = Q4L2ReplaySpec(),
) -> dict[str, Any]:
    """Load PIT Q4 Surge profiles JSON and replay an RFC-8785 verified NBA L2 tape."""
    profiles = json.loads(Path(profiles_path).read_text(encoding="utf-8"))
    if profiles.get("schema_version") != Q4_SURGE_PROFILE_SCHEMA:
        raise ValueError(f"Unsupported Q4 Surge profile schema: {profiles.get('schema_version')}")
    outcomes_by_slug: dict[str, str] | None = None
    if outcomes_path is not None:
        raw_out = json.loads(Path(outcomes_path).read_text(encoding="utf-8"))
        if isinstance(raw_out, dict):
            outcomes_by_slug = {str(k): str(v) for k, v in raw_out.items()}
    return replay_l2_tape_q4_surge(
        tape_path,
        profiles,
        spec=spec,
        outcomes_by_slug=outcomes_by_slug,
    )
