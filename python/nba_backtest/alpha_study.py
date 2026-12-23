"""Outer-loop NBA prediction-market real-data alpha study (Kalshi 1m + ESPN PBP).

Evaluates two strictly PIT outer-loop hypotheses after pre-game T-3min static taker and
pure-score halftime Stern taker were falsified:

  - Hypothesis 3A (Pre-game T-6h..T-15m Shock Dislocation):
      When a game's Kalshi 1-minute top-of-book midpoint jumps >= 400 bps within 15 minutes
      between T-6h and T-15m before tipoff (typical of star injury/lineup news), does the
      market exhibit post-shock continuation (drift) or over-reaction (mean-reversion)
      net of real top-of-book bid/ask spread, +1m reaction lag, and fees?

  - Hypothesis 3B (Halftime Non-Score Features — 3PT Shooting Variance & Star Foul Trouble):
      Using strictly first-half (`period <= 2`) ESPN Play-by-Play events (zero post-game
      boxscore leakage), do 3PT shooting-luck excess points and top-usage player foul trouble
      predict second-half comeback / game winner beyond the live halftime Kalshi real quote
      under chronological Train(60%)/OOS(40%) splits and real-ask execution?

Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`). Explicitly stamped
`KALSHI_1M_TOP_OF_BOOK_NO_DEPTH`: real bid/ask quotes are preserved, while L2 depth beyond
top-of-book is unavailable. On Kalshi's unified binary book, buying HOME = buying NO on
the AWAY contract at `no_ask = round(1.0 - yes_bid, 6)`.
"""

from __future__ import annotations

import concurrent.futures
import json
import math
import urllib.parse
from collections import Counter
from pathlib import Path
from typing import Any

from .historical import _iter_dates, _parse_iso_to_utc_s
from .inplay import DEAD_BALL_BUFFER_SECS, extract_dead_ball_checkpoints
from .kalshi_study import (
    KALSHI_STUDY_FIDELITY,
    KALSHI_TAKER_FEE_RATE,
    POLYMARKET_V2_TAKER_FEE_RATE,
    _parse_kalshi_candle_mid_or_price,
    _parse_kalshi_candle_quotes,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    NbaBacktestSpec,
    build_kalshi_nba_event_ticker,
    compute_fractional_kelly_usd,
    is_valid_prob,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

ALPHA_DATASET_SCHEMA = "monday.nba_outer_loop_alpha_row.v1"
ALPHA_REPORT_SCHEMA = "monday.nba_outer_loop_alpha_report.v1"
LEAGUE_AVG_3PT_PCT = 0.365
PREGAME_SHOCK_LOOKBACK_HOURS = 6
PREGAME_SHOCK_CUTOFF_SECS = 900  # T-15m strictly before tipoff
PREGAME_CLOSE_CUTOFF_SECS = 180  # T-3m pre-tipoff close reference
MIN_SHOCK_DETECTION_BPS = 400.0

_EXCLUDED_FOUL_KEYWORDS = (
    "technical",
    "delay of game",
    "defensive 3-seconds",
    "defensive 3 seconds",
    "ejection",
    "double technical",
)


def _clip_prob(p: float) -> float:
    return min(max(p, 1e-4), 1.0 - 1e-4)


def _logit(p: float) -> float:
    c = _clip_prob(p)
    return math.log(c / (1.0 - c))


def _sigmoid(z: float) -> float:
    if z >= 0.0:
        return 1.0 / (1.0 + math.exp(-min(z, 60.0)))
    ez = math.exp(max(z, -60.0))
    return ez / (1.0 + ez)


def _extract_first_half_nonscore_features(
    summary: dict[str, Any],
    *,
    away_team: str,
    home_team: str,
    halftime_window_start_s: int,
) -> dict[str, Any] | None:
    """Parse strictly first-half (`period <= 2`) shooting, turnover, and foul-trouble features.

    Uses ONLY ESPN Play-by-Play events with `period <= 2` and `wallclock <= halftime_window_start_s`
    (when wallclock is present), never post-game boxscore totals.
    """
    box_teams = (summary.get("boxscore") or {}).get("teams") or []
    team_id_to_side: dict[str, str] = {}
    for entry in box_teams:
        team_obj = entry.get("team") or {}
        tid = str(team_obj.get("id") or "").strip()
        abbr = normalize_espn_team_abbr(str(team_obj.get("abbreviation") or ""))
        if not tid or not abbr:
            continue
        if abbr == away_team:
            team_id_to_side[tid] = "away"
        elif abbr == home_team:
            team_id_to_side[tid] = "home"
    if set(team_id_to_side.values()) != {"away", "home"}:
        return None

    plays = summary.get("plays") or []
    stats: dict[str, dict[str, int]] = {
        "away": {"fg3a": 0, "fg3m": 0, "fg2a": 0, "fg2m": 0, "fta": 0, "ftm": 0, "tov": 0},
        "home": {"fg3a": 0, "fg3m": 0, "fg2a": 0, "fg2m": 0, "fta": 0, "ftm": 0, "tov": 0},
    }
    fouls_by_player: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    usage_by_player: dict[str, Counter[str]] = {"away": Counter(), "home": Counter()}
    first_half_play_count = 0

    for play in plays:
        period_num = (play.get("period") or {}).get("number")
        if not isinstance(period_num, int) or period_num < 1 or period_num > 2:
            continue
        wc_raw = play.get("wallclock")
        if isinstance(wc_raw, str) and wc_raw.strip():
            wc_s = _parse_iso_to_utc_s(wc_raw)
            if wc_s is not None and wc_s > halftime_window_start_s + 5:
                continue
        first_half_play_count += 1

        tid = str((play.get("team") or {}).get("id") or "").strip()
        side = team_id_to_side.get(tid)
        if side is None:
            continue

        participants = play.get("participants") or []
        primary_ath = None
        if participants and isinstance(participants[0], dict):
            aid = (participants[0].get("athlete") or {}).get("id")
            if aid is not None and str(aid).strip():
                primary_ath = str(aid).strip()

        type_text = str((play.get("type") or {}).get("text") or "").lower()
        scoring = bool(play.get("scoringPlay"))
        shooting = bool(play.get("shootingPlay"))
        pts_att = play.get("pointsAttempted")

        if shooting and isinstance(pts_att, int):
            if pts_att == 3:
                stats[side]["fg3a"] += 1
                if scoring:
                    stats[side]["fg3m"] += 1
                if primary_ath:
                    usage_by_player[side][primary_ath] += 100
            elif pts_att == 2:
                stats[side]["fg2a"] += 1
                if scoring:
                    stats[side]["fg2m"] += 1
                if primary_ath:
                    usage_by_player[side][primary_ath] += 100
            elif pts_att == 1:
                stats[side]["fta"] += 1
                if scoring:
                    stats[side]["ftm"] += 1
                if primary_ath:
                    usage_by_player[side][primary_ath] += 44

        if "turnover" in type_text:
            stats[side]["tov"] += 1
            if primary_ath:
                usage_by_player[side][primary_ath] += 100

        if (
            "foul" in type_text
            and not any(k in type_text for k in _EXCLUDED_FOUL_KEYWORDS)
            and primary_ath is not None
        ):
            fouls_by_player[side][primary_ath] += 1

    if first_half_play_count < 40:
        return None
    if (stats["away"]["fg3a"] + stats["away"]["fg2a"]) == 0 or (
        stats["home"]["fg3a"] + stats["home"]["fg2a"]
    ) == 0:
        return None

    away_3pt_luck_pts = 3.0 * (stats["away"]["fg3m"] - LEAGUE_AVG_3PT_PCT * stats["away"]["fg3a"])
    home_3pt_luck_pts = 3.0 * (stats["home"]["fg3m"] - LEAGUE_AVG_3PT_PCT * stats["home"]["fg3a"])
    three_pt_luck_diff = round(away_3pt_luck_pts - home_3pt_luck_pts, 4)

    def _foul_summary(side: str) -> tuple[int, int]:
        fc = fouls_by_player[side]
        n_3plus = sum(1 for cnt in fc.values() if cnt >= 3)
        top3 = [ath for ath, _ in usage_by_player[side].most_common(3)]
        n_top3_3plus = sum(1 for ath in top3 if fc.get(ath, 0) >= 3)
        return n_3plus, n_top3_3plus

    away_foul3, away_key_foul3 = _foul_summary("away")
    home_foul3, home_key_foul3 = _foul_summary("home")

    return {
        "first_half_play_count": first_half_play_count,
        "away_fg3a": stats["away"]["fg3a"],
        "away_fg3m": stats["away"]["fg3m"],
        "home_fg3a": stats["home"]["fg3a"],
        "home_fg3m": stats["home"]["fg3m"],
        "away_fg2a": stats["away"]["fg2a"],
        "away_fg2m": stats["away"]["fg2m"],
        "home_fg2a": stats["home"]["fg2a"],
        "home_fg2m": stats["home"]["fg2m"],
        "away_fta": stats["away"]["fta"],
        "away_ftm": stats["away"]["ftm"],
        "home_fta": stats["home"]["fta"],
        "home_ftm": stats["home"]["ftm"],
        "away_tov": stats["away"]["tov"],
        "home_tov": stats["home"]["tov"],
        "tov_diff": stats["away"]["tov"] - stats["home"]["tov"],
        "fga_diff": (stats["away"]["fg3a"] + stats["away"]["fg2a"])
        - (stats["home"]["fg3a"] + stats["home"]["fg2a"]),
        "away_3pt_luck_pts": round(away_3pt_luck_pts, 4),
        "home_3pt_luck_pts": round(home_3pt_luck_pts, 4),
        "three_pt_luck_diff": three_pt_luck_diff,
        "away_fouls_3plus_players": away_foul3,
        "home_fouls_3plus_players": home_foul3,
        "away_key_foul_trouble": away_key_foul3,
        "home_key_foul_trouble": home_key_foul3,
        "key_foul_trouble_diff": away_key_foul3 - home_key_foul3,
    }


def _closest_quote_in_window(
    quote_pts: list[tuple[int, float, float, float]],
    target_ts: int,
    *,
    lo_ts: int,
    hi_ts: int,
) -> tuple[int, float, float, float] | None:
    cands = [q for q in quote_pts if lo_ts <= q[0] <= hi_ts]
    if not cands:
        return None
    return min(cands, key=lambda q: (abs(q[0] - target_ts), q[0]))


def _closest_mid_in_window(
    mid_pts: list[tuple[int, float]],
    target_ts: int,
    *,
    lo_ts: int,
    hi_ts: int,
) -> tuple[int, float] | None:
    cands = [m for m in mid_pts if lo_ts <= m[0] <= hi_ts]
    if not cands:
        return None
    return min(cands, key=lambda m: (abs(m[0] - target_ts), m[0]))


def _detect_pregame_shock(
    quote_pts: list[tuple[int, float, float, float]],
    mid_pts: list[tuple[int, float]],
    *,
    tipoff_ts: int,
    min_shock_bps: float = MIN_SHOCK_DETECTION_BPS,
) -> dict[str, Any] | None:
    """Find the earliest strict-PIT >= min_shock_bps 15-minute move in [T-6h, T-15m]."""
    win_start = tipoff_ts - PREGAME_SHOCK_LOOKBACK_HOURS * 3600
    shock_cutoff = tipoff_ts - PREGAME_SHOCK_CUTOFF_SECS
    close_cutoff = tipoff_ts - PREGAME_CLOSE_CUTOFF_SECS

    pre_quotes = [q for q in quote_pts if win_start <= q[0] <= close_cutoff]
    pre_mids = [m for m in mid_pts if win_start <= m[0] <= close_cutoff]
    if len(pre_quotes) < 20:
        return None

    close_q = pre_quotes[-1]
    min_prob_jump = min_shock_bps / 10_000.0

    for q in pre_quotes:
        ts, bid, ask, mid = q
        if ts > shock_cutoff:
            break
        prev_target = ts - 900
        prev = _closest_quote_in_window(
            pre_quotes,
            prev_target,
            lo_ts=prev_target - 60,
            hi_ts=prev_target + 60,
        )
        if prev is None or prev[0] >= ts:
            continue
        delta = mid - prev[3]
        if abs(delta) < min_prob_jump:
            continue

        # Realistic +1m execution quote strictly after shock detection and <= T-3m
        lag1 = _closest_quote_in_window(
            pre_quotes,
            ts + 60,
            lo_ts=ts + 60,
            hi_ts=min(ts + 180, close_cutoff),
        )
        m15 = _closest_mid_in_window(
            pre_mids, ts + 900, lo_ts=ts + 780, hi_ts=min(ts + 1020, close_cutoff)
        )
        m30 = _closest_mid_in_window(
            pre_mids, ts + 1800, lo_ts=ts + 1680, hi_ts=min(ts + 1920, close_cutoff)
        )
        m60 = _closest_mid_in_window(
            pre_mids, ts + 3600, lo_ts=ts + 3480, hi_ts=min(ts + 3720, close_cutoff)
        )

        return {
            "shock_ts": ts,
            "shock_prev_ts": prev[0],
            "shock_mins_before_tipoff": round((tipoff_ts - ts) / 60.0, 2),
            "shock_prev_away_mid": prev[3],
            "shock_away_bid": bid,
            "shock_away_ask": ask,
            "shock_away_mid": mid,
            "shock_spread_bps": round((ask - bid) * 10_000.0, 2),
            "shock_delta_bps": round(delta * 10_000.0, 2),
            "shock_abs_bps": round(abs(delta) * 10_000.0, 2),
            "shock_direction": "away" if delta > 0 else "home",
            "lag1m_ts": lag1[0] if lag1 else None,
            "lag1m_away_bid": lag1[1] if lag1 else None,
            "lag1m_away_ask": lag1[2] if lag1 else None,
            "lag1m_away_mid": lag1[3] if lag1 else None,
            "post_15m_away_mid": m15[1] if m15 else None,
            "post_30m_away_mid": m30[1] if m30 else None,
            "post_60m_away_mid": m60[1] if m60 else None,
            "close_t3m_ts": close_q[0],
            "close_t3m_away_bid": close_q[1],
            "close_t3m_away_ask": close_q[2],
            "close_t3m_away_mid": close_q[3],
        }
    return None


def _process_single_alpha_game(
    item: dict[str, Any],
    *,
    dead_ball_buffer_secs: int,
    min_shock_bps: float,
    fetch_fn: Any,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    date_iso = item["date_iso"]
    away_team = item["away_team"]
    home_team = item["home_team"]
    espn_winner = item["espn_winner"]
    tipoff_ts = item["tipoff_ts"]
    ev_id = item["ev_id"]
    poly_slug = f"nba-{away_team.lower()}-{home_team.lower()}-{date_iso}"
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away_team, home_team)
    away_ticker = f"{event_ticker}-{away_team}"
    home_ticker = f"{event_ticker}-{home_team}"

    # 1. Dual-ticker Kalshi settlement verification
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

    # 2. Fetch ESPN Summary PBP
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
    ht_cp = next((cp for cp in all_cps if cp["regime"] == "halftime"), None)

    # 3. Fetch Kalshi 1m candlesticks from T-6h through post-halftime + 15m (single API call!)
    fetch_start_ts = tipoff_ts - PREGAME_SHOCK_LOOKBACK_HOURS * 3600
    fetch_end_ts = (
        ht_cp["next_play_wallclock_s"] + 900 if ht_cp is not None else tipoff_ts + 7200
    )
    url = (
        f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
        f"markets/{away_ticker}/candlesticks?"
        + urllib.parse.urlencode(
            {
                "start_ts": str(fetch_start_ts),
                "end_ts": str(fetch_end_ts),
                "period_interval": "1",
            }
        )
    )
    try:
        kc_raw = fetch_fn(url)
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"kalshi_candles_error:{exc}"}
    raw_candles = (kc_raw.get("candlesticks") if isinstance(kc_raw, dict) else []) or []
    if not raw_candles:
        return None, {"event_ticker": event_ticker, "reason": "empty_kalshi_candles"}

    quote_pts = [q for c in raw_candles if (q := _parse_kalshi_candle_quotes(c)) is not None]
    quote_pts.sort(key=lambda q: q[0])
    mid_pts = [m for c in raw_candles if (m := _parse_kalshi_candle_mid_or_price(c)) is not None]
    mid_pts.sort(key=lambda m: m[0])

    # Pre-game T-3m close anchor
    close_cutoff = tipoff_ts - PREGAME_CLOSE_CUTOFF_SECS
    pre_mids = [m for m in mid_pts if m[0] <= close_cutoff]
    pregame_close_away_prob = pre_mids[-1][1] if pre_mids else None

    # Hypothesis 3A: Pre-game T-6h..T-15m shock detection
    pregame_shock = _detect_pregame_shock(
        quote_pts,
        mid_pts,
        tipoff_ts=tipoff_ts,
        min_shock_bps=min_shock_bps,
    )

    # Hypothesis 3B: Halftime strict-PIT non-score features + real halftime top-of-book quote
    halftime_data: dict[str, Any] | None = None
    if ht_cp is not None:
        w_start = ht_cp["window_start_s"]
        w_end = ht_cp["window_end_s"]
        in_win = [q for q in quote_pts if w_start <= q[0] <= w_end]
        nonscore = _extract_first_half_nonscore_features(
            summ,
            away_team=away_team,
            home_team=home_team,
            halftime_window_start_s=w_start,
        )
        if in_win and nonscore is not None:
            k_ts, k_bid, k_ask, k_mid = in_win[0]
            markout_target = ht_cp["next_play_wallclock_s"] + 300
            post5 = _closest_mid_in_window(
                mid_pts,
                markout_target,
                lo_ts=markout_target - 60,
                hi_ts=markout_target + 60,
            )
            halftime_data = {
                "window_start_s": w_start,
                "window_end_s": w_end,
                "next_play_wallclock_s": ht_cp["next_play_wallclock_s"],
                "away_score": ht_cp["away_score"],
                "home_score": ht_cp["home_score"],
                "score_diff": ht_cp["score_diff"],
                "kalshi_live_candle_end_ts": k_ts,
                "kalshi_away_bid": k_bid,
                "kalshi_away_ask": k_ask,
                "kalshi_away_mid": k_mid,
                "kalshi_spread_bps": round((k_ask - k_bid) * 10_000.0, 2),
                "kalshi_post_5m_ts": post5[0] if post5 else None,
                "kalshi_post_5m_away_mid": post5[1] if post5 else None,
                **nonscore,
            }

    if pregame_shock is None and halftime_data is None:
        return None, {"event_ticker": event_ticker, "reason": "neither_shock_nor_halftime"}

    row = {
        "schema_version": ALPHA_DATASET_SCHEMA,
        "data_fidelity": KALSHI_STUDY_FIDELITY,
        "date_iso": date_iso,
        "poly_slug": poly_slug,
        "kalshi_event_ticker": event_ticker,
        "away_team": away_team,
        "home_team": home_team,
        "winner_team": espn_winner,
        "tipoff_utc_s": tipoff_ts,
        "settled_utc_ms": settled_utc_ms,
        "pregame_close_away_prob": pregame_close_away_prob,
        "pregame_shock": pregame_shock,
        "halftime": halftime_data,
    }
    return row, None


def fetch_outer_loop_alpha_dataset(
    start_date: str,
    end_date: str,
    out_path: Path,
    *,
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS,
    min_shock_bps: float = MIN_SHOCK_DETECTION_BPS,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch finalized NBA games for Hypothesis 3A (pre-game shocks) & 3B (1H non-score features)."""
    candidates: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []

    for date_iso in _iter_dates(start_date, end_date):
        compact = date_iso.replace("-", "")
        sb = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
        )
        for ev in sb.get("events") or []:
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
            if away_c.get("winner") is True and home_c.get("winner") is False:
                espn_winner = away_team
            elif home_c.get("winner") is True and away_c.get("winner") is False:
                espn_winner = home_team
            else:
                continue
            ev_id = str(ev.get("id") or "").strip()
            if not ev_id:
                continue
            candidates.append(
                {
                    "date_iso": date_iso,
                    "away_team": away_team,
                    "home_team": home_team,
                    "espn_winner": espn_winner,
                    "tipoff_ts": tipoff_ts,
                    "ev_id": ev_id,
                }
            )

    rows: list[dict[str, Any]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [
            pool.submit(
                _process_single_alpha_game,
                item,
                dead_ball_buffer_secs=dead_ball_buffer_secs,
                min_shock_bps=min_shock_bps,
                fetch_fn=fetch_fn,
            )
            for item in candidates
        ]
        for fut in concurrent.futures.as_completed(futs):
            row, err = fut.result()
            if err is not None:
                skipped.append(err)
            elif row is not None:
                rows.append(row)

    rows.sort(key=lambda r: (r["date_iso"], r["tipoff_utc_s"], r["poly_slug"]))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as fh:
        for r in rows:
            fh.write(json.dumps(r, sort_keys=True, separators=(",", ":")) + "\n")

    return {
        "schema_version": "monday.nba_outer_loop_alpha_fetch_manifest.v1",
        "data_fidelity": KALSHI_STUDY_FIDELITY,
        "date_range": [start_date, end_date],
        "games_candidate": len(candidates),
        "games_written": len(rows),
        "games_with_pregame_shock": sum(1 for r in rows if r["pregame_shock"] is not None),
        "games_with_halftime_nonscore": sum(1 for r in rows if r["halftime"] is not None),
        "games_skipped": len(skipped),
        "skip_reasons": dict(Counter(str(s.get("reason", "unknown")).split(":")[0] for s in skipped)),
        "dataset_path": str(out_path),
    }


def _evaluate_trade_list(
    trades: list[dict[str, Any]],
    *,
    bankroll_usd: float = 5_000.0,
    max_single_event_usd: float = 500.0,
    fractional_kelly: float = 0.15,
    fee_rate: float = POLYMARKET_V2_TAKER_FEE_RATE,
) -> dict[str, Any]:
    """Score independent per-game real-ask trades with exact settlement-event drawdown & binomial z."""
    if not trades:
        return {
            "trades": 0,
            "win_rate": None,
            "mean_entry_ask": None,
            "mean_eff_cost": None,
            "binomial_z_vs_ask": None,
            "binomial_z_vs_eff_cost": None,
            "realized_pnl_usd": 0.0,
            "net_return_bps": 0.0,
            "max_drawdown_pct": 0.0,
            "mean_markout_bps": None,
        }

    # Ensure strictly 1 independent trade per game (earliest if duplicates exist)
    dedup: dict[str, dict[str, Any]] = {}
    for tr in trades:
        slug = tr["poly_slug"]
        if slug not in dedup:
            dedup[slug] = tr
    ordered = sorted(dedup.values(), key=lambda t: (t["settled_utc_ms"], t["poly_slug"]))

    n = len(ordered)
    wins = 0
    ask_sum = 0.0
    eff_sum = 0.0
    var_ask_sum = 0.0
    var_eff_sum = 0.0
    total_pnl = 0.0
    markouts: list[float] = []
    pnl_by_settle: dict[int, float] = {}

    kelly_spec = NbaBacktestSpec(
        reference_capital_usd=bankroll_usd,
        max_per_game_usd=max_single_event_usd,
        kelly_fraction=fractional_kelly,
    )
    for tr in ordered:
        ask = float(tr["entry_ask"])
        fair = float(tr["fair_prob"])
        won = bool(tr["won"])
        fee = polymarket_v2_taker_fee_per_share(ask, rate=fee_rate)
        eff = min(0.999, ask + fee)
        if tr.get("fixed_stake_usd") is not None:
            stake = float(tr["fixed_stake_usd"])
        else:
            stake = compute_fractional_kelly_usd(
                fair_prob=fair,
                entry_cost=eff,
                spec=kelly_spec,
            )
            if stake <= 0.0:
                continue
        shares = stake / ask
        pnl = (shares * (1.0 if won else 0.0)) - stake - (shares * fee)
        total_pnl += pnl
        wins += int(won)
        ask_sum += ask
        eff_sum += eff
        var_ask_sum += ask * (1.0 - ask)
        var_eff_sum += eff * (1.0 - eff)
        ts_settle = int(tr["settled_utc_ms"])
        pnl_by_settle[ts_settle] = pnl_by_settle.get(ts_settle, 0.0) + pnl
        if tr.get("markout_bps") is not None:
            markouts.append(float(tr["markout_bps"]))

    # Chronological settlement-event max drawdown
    equity = bankroll_usd
    peak = bankroll_usd
    max_dd = 0.0
    for ts_s in sorted(pnl_by_settle):
        equity += pnl_by_settle[ts_s]
        if equity > peak:
            peak = equity
        if peak > 0.0:
            dd = (peak - equity) / peak
            if dd > max_dd:
                max_dd = dd

    z_ask = (wins - ask_sum) / math.sqrt(var_ask_sum) if var_ask_sum > 0.0 else 0.0
    z_eff = (wins - eff_sum) / math.sqrt(var_eff_sum) if var_eff_sum > 0.0 else 0.0

    return {
        "trades": n,
        "win_rate": round(wins / n, 6),
        "mean_entry_ask": round(ask_sum / n, 6),
        "mean_eff_cost": round(eff_sum / n, 6),
        "binomial_z_vs_ask": round(z_ask, 4),
        "binomial_z_vs_eff_cost": round(z_eff, 4),
        "realized_pnl_usd": round(total_pnl, 2),
        "net_return_bps": round((total_pnl / bankroll_usd) * 10_000.0, 2),
        "max_drawdown_pct": round(max_dd * 100.0, 2),
        "mean_markout_bps": round(sum(markouts) / len(markouts), 2) if markouts else None,
    }


def _evaluate_shock_hypothesis(
    rows: list[dict[str, Any]],
    *,
    thresholds_bps: tuple[float, ...] = (400.0, 600.0, 800.0),
) -> dict[str, Any]:
    """Evaluate Hypothesis 3A: Pre-game T-6h..T-15m shock drift vs mean-reversion."""
    shock_rows = [r for r in rows if r.get("pregame_shock") is not None]
    shock_rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))

    def _run_subset(subset: list[dict[str, Any]]) -> dict[str, Any]:
        by_thresh: dict[str, Any] = {}
        for th in thresholds_bps:
            matched = [r for r in subset if float(r["pregame_shock"]["shock_abs_bps"]) >= th]
            drift_15: list[float] = []
            drift_30: list[float] = []
            drift_60: list[float] = []
            drift_close: list[float] = []
            follow_t0_trades: list[dict[str, Any]] = []
            fade_t0_trades: list[dict[str, Any]] = []
            follow_lag1_trades: list[dict[str, Any]] = []
            fade_lag1_trades: list[dict[str, Any]] = []

            for r in matched:
                sh = r["pregame_shock"]
                away_won = r["winner_team"] == r["away_team"]
                sign = 1.0 if sh["shock_direction"] == "away" else -1.0
                mid0 = float(sh["shock_away_mid"])
                if sh.get("post_15m_away_mid") is not None:
                    drift_15.append(sign * (float(sh["post_15m_away_mid"]) - mid0) * 10_000.0)
                if sh.get("post_30m_away_mid") is not None:
                    drift_30.append(sign * (float(sh["post_30m_away_mid"]) - mid0) * 10_000.0)
                if sh.get("post_60m_away_mid") is not None:
                    drift_60.append(sign * (float(sh["post_60m_away_mid"]) - mid0) * 10_000.0)
                if sh.get("close_t3m_away_mid") is not None:
                    drift_close.append(sign * (float(sh["close_t3m_away_mid"]) - mid0) * 10_000.0)

                def _make_pair(
                    bid_val: float, ask_val: float, close_mid_opt: float | None
                ) -> tuple[dict[str, Any], dict[str, Any]]:
                    # Buying AWAY uses away_ask; buying HOME uses NO ask = 1 - away_bid
                    away_ask = round(ask_val, 6)
                    home_ask = round(1.0 - bid_val, 6)
                    if sh["shock_direction"] == "away":
                        follow_ask, follow_won = away_ask, away_won
                        fade_ask, fade_won = home_ask, (not away_won)
                        follow_mk = (
                            (float(close_mid_opt) - away_ask) * 10_000.0
                            if close_mid_opt is not None
                            else None
                        )
                        fade_mk = (
                            ((1.0 - float(close_mid_opt)) - home_ask) * 10_000.0
                            if close_mid_opt is not None
                            else None
                        )
                    else:
                        follow_ask, follow_won = home_ask, (not away_won)
                        fade_ask, fade_won = away_ask, away_won
                        follow_mk = (
                            ((1.0 - float(close_mid_opt)) - home_ask) * 10_000.0
                            if close_mid_opt is not None
                            else None
                        )
                        fade_mk = (
                            (float(close_mid_opt) - away_ask) * 10_000.0
                            if close_mid_opt is not None
                            else None
                        )
                    base = {
                        "poly_slug": r["poly_slug"],
                        "settled_utc_ms": r["settled_utc_ms"],
                        "fixed_stake_usd": 100.0,
                    }
                    return (
                        {
                            **base,
                            "entry_ask": follow_ask,
                            "fair_prob": follow_ask,
                            "won": follow_won,
                            "markout_bps": follow_mk,
                        },
                        {
                            **base,
                            "entry_ask": fade_ask,
                            "fair_prob": fade_ask,
                            "won": fade_won,
                            "markout_bps": fade_mk,
                        },
                    )

                f_tr, r_tr = _make_pair(
                    float(sh["shock_away_bid"]),
                    float(sh["shock_away_ask"]),
                    sh.get("close_t3m_away_mid"),
                )
                if is_valid_prob(f_tr["entry_ask"]):
                    follow_t0_trades.append(f_tr)
                if is_valid_prob(r_tr["entry_ask"]):
                    fade_t0_trades.append(r_tr)

                if sh.get("lag1m_away_bid") is not None and sh.get("lag1m_away_ask") is not None:
                    fl_tr, rl_tr = _make_pair(
                        float(sh["lag1m_away_bid"]),
                        float(sh["lag1m_away_ask"]),
                        sh.get("close_t3m_away_mid"),
                    )
                    if is_valid_prob(fl_tr["entry_ask"]):
                        follow_lag1_trades.append(fl_tr)
                    if is_valid_prob(rl_tr["entry_ask"]):
                        fade_lag1_trades.append(rl_tr)

            def _mean_or_none(vals: list[float]) -> float | None:
                return round(sum(vals) / len(vals), 2) if vals else None

            by_thresh[f"ge_{int(th)}bps"] = {
                "n_games": len(matched),
                "mean_drift_15m_bps": _mean_or_none(drift_15),
                "mean_drift_30m_bps": _mean_or_none(drift_30),
                "mean_drift_60m_bps": _mean_or_none(drift_60),
                "mean_drift_to_close_bps": _mean_or_none(drift_close),
                "follow_shock_t0_poly_v2_fee": _evaluate_trade_list(
                    follow_t0_trades, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
                ),
                "follow_shock_lag1m_poly_v2_fee": _evaluate_trade_list(
                    follow_lag1_trades, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
                ),
                "follow_shock_lag1m_kalshi_fee": _evaluate_trade_list(
                    follow_lag1_trades, fee_rate=KALSHI_TAKER_FEE_RATE
                ),
                "fade_shock_t0_poly_v2_fee": _evaluate_trade_list(
                    fade_t0_trades, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
                ),
                "fade_shock_lag1m_poly_v2_fee": _evaluate_trade_list(
                    fade_lag1_trades, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
                ),
                "fade_shock_lag1m_kalshi_fee": _evaluate_trade_list(
                    fade_lag1_trades, fee_rate=KALSHI_TAKER_FEE_RATE
                ),
            }
        return by_thresh

    split_idx = int(len(shock_rows) * 0.6)
    return {
        "n_shock_games_total": len(shock_rows),
        "full": _run_subset(shock_rows),
        "early_60pct": _run_subset(shock_rows[:split_idx]),
        "late_40pct_oos": _run_subset(shock_rows[split_idx:]),
    }


def _l2_logistic_loss(
    w: list[float],
    x_rows: list[list[float]],
    offsets: list[float],
    y_vals: list[float],
    *,
    l2_lambda: float,
) -> float:
    total = 0.0
    for xi, off, yi in zip(x_rows, offsets, y_vals):
        eta = off + sum(wj * xij for wj, xij in zip(w, xi))
        # Numerically stable log(1 + exp(eta)) - yi * eta
        if eta >= 0.0:
            total += eta + math.log1p(math.exp(-min(eta, 60.0))) - yi * eta
        else:
            total += math.log1p(math.exp(max(eta, -60.0))) - yi * eta
    for j, wj in enumerate(w):
        reg = 1e-3 if j == 0 else l2_lambda
        total += 0.5 * reg * wj * wj
    return total


def _fit_l2_logistic_residual(
    x_rows: list[list[float]],
    offsets: list[float],
    y_vals: list[float],
    *,
    l2_lambda: float = 10.0,
    iters: int = 40,
) -> tuple[list[float], bool]:
    """Pure-stdlib damped Newton-IRLS L2 logistic regression with backtracking line search."""
    if not x_rows:
        return [], False
    d = len(x_rows[0])
    w = [0.0] * d
    cur_loss = _l2_logistic_loss(w, x_rows, offsets, y_vals, l2_lambda=l2_lambda)
    converged = False

    for _ in range(iters):
        grad = [0.0] * d
        hess = [[0.0] * d for _ in range(d)]
        for xi, off, yi in zip(x_rows, offsets, y_vals):
            eta = off + sum(wj * xij for wj, xij in zip(w, xi))
            p = _sigmoid(eta)
            err = p - yi
            wt = max(p * (1.0 - p), 1e-6)
            for j in range(d):
                grad[j] += err * xi[j]
                for k in range(d):
                    hess[j][k] += wt * xi[j] * xi[k]
        # Regularize feature slopes (index >= 1), leave intercept (index 0) lightly damped
        for j in range(d):
            reg = 1e-3 if j == 0 else l2_lambda
            grad[j] += reg * w[j]
            hess[j][j] += reg

        grad_inf = max(abs(g) for g in grad)
        if grad_inf < 1e-6:
            converged = True
            break

        # Gaussian elimination with partial pivoting on small d x d system (d <= 6)
        aug = [hess[j][:] + [-grad[j]] for j in range(d)]
        singular = False
        for col in range(d):
            piv = max(range(col, d), key=lambda r: abs(aug[r][col]))
            if abs(aug[piv][col]) < 1e-12:
                singular = True
                break
            aug[col], aug[piv] = aug[piv], aug[col]
            pv = aug[col][col]
            for k in range(col, d + 1):
                aug[col][k] /= pv
            for r in range(d):
                if r == col:
                    continue
                fac = aug[r][col]
                for k in range(col, d + 1):
                    aug[r][k] -= fac * aug[col][k]
        if singular:
            return w, False

        step = [aug[j][d] for j in range(d)]
        if not all(math.isfinite(s) for s in step):
            return w, False
        directional_deriv = sum(gj * sj for gj, sj in zip(grad, step))
        if directional_deriv >= 0.0:
            # Fallback to steepest descent direction if numerical Hessian is non-descent
            step = [-gj for gj in grad]
            directional_deriv = -sum(gj * gj for gj in grad)

        # Backtracking Armijo line search to guarantee monotonic decrease and prevent divergence
        alpha = 1.0
        accepted = False
        for _ in range(30):
            cand = [wj + alpha * sj for wj, sj in zip(w, step)]
            cand_loss = _l2_logistic_loss(cand, x_rows, offsets, y_vals, l2_lambda=l2_lambda)
            if math.isfinite(cand_loss) and cand_loss <= cur_loss + 1e-4 * alpha * directional_deriv:
                w = cand
                cur_loss = cand_loss
                accepted = True
                break
            alpha *= 0.5
        if not accepted:
            return w, False
        if max(abs(alpha * s) for s in step) < 1e-7:
            converged = True
            break

    if not converged:
        # Final gradient check after last step
        grad = [0.0] * d
        for xi, off, yi in zip(x_rows, offsets, y_vals):
            p = _sigmoid(off + sum(wj * xij for wj, xij in zip(w, xi)))
            err = p - yi
            for j in range(d):
                grad[j] += err * xi[j]
        for j in range(d):
            grad[j] += (1e-3 if j == 0 else l2_lambda) * w[j]
        converged = max(abs(g) for g in grad) < 1e-4
    return w, converged


def _evaluate_halftime_nonscore_hypothesis(
    rows: list[dict[str, Any]],
    *,
    l2_lambda: float = 10.0,
    min_model_edge_bps: float = 150.0,
) -> dict[str, Any]:
    """Evaluate Hypothesis 3B: Halftime strict-PIT 3PT shooting-variance & foul-trouble features."""
    ht_rows = [r for r in rows if r.get("halftime") is not None]
    ht_rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))

    def _run_zero_fit_priors(subset: list[dict[str, Any]]) -> dict[str, Any]:
        fade_3pt_6: list[dict[str, Any]] = []
        fade_3pt_9: list[dict[str, Any]] = []
        fade_foul: list[dict[str, Any]] = []

        for r in subset:
            ht = r["halftime"]
            away_won = r["winner_team"] == r["away_team"]
            away_ask = round(float(ht["kalshi_away_ask"]), 6)
            home_ask = round(1.0 - float(ht["kalshi_away_bid"]), 6)
            post5 = ht.get("kalshi_post_5m_away_mid")

            def _make_trade(buy_away: bool) -> dict[str, Any]:
                ask = away_ask if buy_away else home_ask
                won = away_won if buy_away else (not away_won)
                mk = None
                if post5 is not None:
                    mk = (
                        (float(post5) - ask) * 10_000.0
                        if buy_away
                        else ((1.0 - float(post5)) - ask) * 10_000.0
                    )
                return {
                    "poly_slug": r["poly_slug"],
                    "settled_utc_ms": r["settled_utc_ms"],
                    "entry_ask": ask,
                    "fair_prob": ask,
                    "won": won,
                    "fixed_stake_usd": 100.0,
                    "markout_bps": mk,
                }

            luck = float(ht["three_pt_luck_diff"])
            if abs(luck) >= 6.0:
                # Positive luck_diff => away got lucky from 3PT => fade away (buy home)
                tr = _make_trade(buy_away=(luck < 0.0))
                if is_valid_prob(tr["entry_ask"]):
                    fade_3pt_6.append(tr)
            if abs(luck) >= 9.0:
                tr = _make_trade(buy_away=(luck < 0.0))
                if is_valid_prob(tr["entry_ask"]):
                    fade_3pt_9.append(tr)

            foul_diff = int(ht["key_foul_trouble_diff"])
            if abs(foul_diff) >= 1:
                # Positive foul_diff => away top-3 usage players in foul trouble => fade away (buy home)
                tr = _make_trade(buy_away=(foul_diff < 0))
                if is_valid_prob(tr["entry_ask"]):
                    fade_foul.append(tr)

        return {
            "n_halftime_games": len(subset),
            "fade_3pt_luck_ge_6pts_poly_v2_fee": _evaluate_trade_list(
                fade_3pt_6, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
            ),
            "fade_3pt_luck_ge_6pts_kalshi_fee": _evaluate_trade_list(
                fade_3pt_6, fee_rate=KALSHI_TAKER_FEE_RATE
            ),
            "fade_3pt_luck_ge_9pts_poly_v2_fee": _evaluate_trade_list(
                fade_3pt_9, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
            ),
            "fade_key_foul_trouble_ge_1_poly_v2_fee": _evaluate_trade_list(
                fade_foul, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
            ),
        }

    split_idx = int(len(ht_rows) * 0.6)
    raw_train_rows = ht_rows[:split_idx]
    oos_rows = ht_rows[split_idx:]
    # Strict PIT label availability purge: drop any training game whose final settlement timestamp
    # exceeds the earliest OOS halftime decision timestamp so zero future labels leak across the split.
    if oos_rows:
        first_oos_decision_ms = min(
            int(r["halftime"]["kalshi_live_candle_end_ts"]) * 1000 for r in oos_rows
        )
        train_rows = [
            r for r in raw_train_rows if int(r["settled_utc_ms"]) <= first_oos_decision_ms
        ]
        purged_train_games = len(raw_train_rows) - len(train_rows)
    else:
        train_rows = raw_train_rows
        purged_train_games = 0

    # Train-only L2 logistic residual over Kalshi halftime market logit
    feat_names = ["three_pt_luck_diff", "key_foul_trouble_diff", "tov_diff"]
    model_oos_summary: dict[str, Any] = {
        "status": "insufficient_samples",
        "train_games": len(train_rows),
        "purged_train_games": purged_train_games,
        "oos_games": len(oos_rows),
    }

    if len(train_rows) >= 20 and len(oos_rows) >= 10:
        means: dict[str, float] = {}
        stds: dict[str, float] = {}
        for fn in feat_names:
            vals = [float(r["halftime"][fn]) for r in train_rows]
            mu = sum(vals) / len(vals)
            var = sum((v - mu) ** 2 for v in vals) / len(vals)
            means[fn] = mu
            stds[fn] = math.sqrt(var) if var > 1e-12 else 1.0

        def _row_x(r: dict[str, Any]) -> list[float]:
            ht = r["halftime"]
            return [1.0] + [(float(ht[fn]) - means[fn]) / stds[fn] for fn in feat_names]

        x_train = [_row_x(r) for r in train_rows]
        off_train = [_logit(float(r["halftime"]["kalshi_away_mid"])) for r in train_rows]
        y_train = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in train_rows]
        weights, converged = _fit_l2_logistic_residual(
            x_train, off_train, y_train, l2_lambda=l2_lambda
        )
        if not converged:
            model_oos_summary = {
                "status": "failed_to_converge",
                "train_games": len(train_rows),
                "purged_train_games": purged_train_games,
                "oos_games": len(oos_rows),
                "l2_lambda": l2_lambda,
            }
        else:
            mkt_briers: list[float] = []
            mod_briers: list[float] = []
            oos_trades_v2: list[dict[str, Any]] = []
            oos_trades_kalshi: list[dict[str, Any]] = []
            min_edge = min_model_edge_bps / 10_000.0

            for r in oos_rows:
                ht = r["halftime"]
                y = 1.0 if r["winner_team"] == r["away_team"] else 0.0
                mkt_p = float(ht["kalshi_away_mid"])
                xi = _row_x(r)
                mod_p = _sigmoid(_logit(mkt_p) + sum(wj * xij for wj, xij in zip(weights, xi)))
                mkt_briers.append((mkt_p - y) ** 2)
                mod_briers.append((mod_p - y) ** 2)

                away_ask = round(float(ht["kalshi_away_ask"]), 6)
                home_ask = round(1.0 - float(ht["kalshi_away_bid"]), 6)
                post5 = ht.get("kalshi_post_5m_away_mid")

                for fee_r, bucket in (
                    (POLYMARKET_V2_TAKER_FEE_RATE, oos_trades_v2),
                    (KALSHI_TAKER_FEE_RATE, oos_trades_kalshi),
                ):
                    away_eff = min(
                        0.999,
                        away_ask + polymarket_v2_taker_fee_per_share(away_ask, rate=fee_r),
                    )
                    home_eff = min(
                        0.999,
                        home_ask + polymarket_v2_taker_fee_per_share(home_ask, rate=fee_r),
                    )
                    away_edge = mod_p - away_eff
                    home_edge = (1.0 - mod_p) - home_eff
                    if away_edge >= min_edge and away_edge >= home_edge and is_valid_prob(away_ask):
                        mk = (float(post5) - away_ask) * 10_000.0 if post5 is not None else None
                        bucket.append(
                            {
                                "poly_slug": r["poly_slug"],
                                "settled_utc_ms": r["settled_utc_ms"],
                                "entry_ask": away_ask,
                                "fair_prob": mod_p,
                                "won": y == 1.0,
                                "markout_bps": mk,
                            }
                        )
                    elif home_edge >= min_edge and is_valid_prob(home_ask):
                        mk = (
                            ((1.0 - float(post5)) - home_ask) * 10_000.0
                            if post5 is not None
                            else None
                        )
                        bucket.append(
                            {
                                "poly_slug": r["poly_slug"],
                                "settled_utc_ms": r["settled_utc_ms"],
                                "entry_ask": home_ask,
                                "fair_prob": 1.0 - mod_p,
                                "won": y == 0.0,
                                "markout_bps": mk,
                            }
                        )

            mkt_b = sum(mkt_briers) / len(mkt_briers)
            mod_b = sum(mod_briers) / len(mod_briers)
            skill = (mkt_b - mod_b) / mkt_b if mkt_b > 0.0 else 0.0
            model_oos_summary = {
                "status": "evaluated",
                "train_games": len(train_rows),
                "purged_train_games": purged_train_games,
                "oos_games": len(oos_rows),
                "l2_lambda": l2_lambda,
                "fitted_weights": {
                    "intercept": round(weights[0], 6),
                    **{fn: round(weights[i + 1], 6) for i, fn in enumerate(feat_names)},
                },
                "oos_market_brier": round(mkt_b, 6),
                "oos_model_brier": round(mod_b, 6),
                "oos_brier_skill_vs_market": round(skill, 6),
                "oos_real_ask_poly_v2_fee": _evaluate_trade_list(
                    oos_trades_v2, fee_rate=POLYMARKET_V2_TAKER_FEE_RATE
                ),
                "oos_real_ask_kalshi_fee": _evaluate_trade_list(
                    oos_trades_kalshi, fee_rate=KALSHI_TAKER_FEE_RATE
                ),
            }

    return {
        "n_halftime_games_total": len(ht_rows),
        "zero_fit_priors_full": _run_zero_fit_priors(ht_rows),
        "zero_fit_priors_early_60pct": _run_zero_fit_priors(train_rows),
        "zero_fit_priors_late_40pct_oos": _run_zero_fit_priors(oos_rows),
        "train_fitted_nonscore_residual_oos": model_oos_summary,
    }


def run_outer_loop_alpha_study(
    dataset_path: Path,
    *,
    l2_lambda: float = 10.0,
    min_model_edge_bps: float = 150.0,
) -> dict[str, Any]:
    """Run strict-PIT evaluation of Hypothesis 3A (pre-game shocks) & 3B (halftime non-score)."""
    raw_bytes = dataset_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})
    rows: list[dict[str, Any]] = []
    pit_violations = 0

    for line in raw_bytes.decode("utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        r = json.loads(s)
        if r.get("schema_version") != ALPHA_DATASET_SCHEMA:
            raise ValueError(f"Unsupported schema_version: {r.get('schema_version')}")
        tip = int(r["tipoff_utc_s"])
        sh = r.get("pregame_shock")
        if sh is not None:
            if int(sh["shock_ts"]) > tip - PREGAME_SHOCK_CUTOFF_SECS:
                pit_violations += 1
                continue
            if sh.get("lag1m_ts") is not None and int(sh["lag1m_ts"]) <= int(sh["shock_ts"]):
                pit_violations += 1
                continue
        ht = r.get("halftime")
        if ht is not None:
            if int(ht["kalshi_live_candle_end_ts"]) > int(ht["window_end_s"]):
                pit_violations += 1
                continue
        rows.append(r)

    if not rows:
        raise ValueError(f"No valid rows in {dataset_path}")

    dates = sorted({r["date_iso"] for r in rows})
    h3a = _evaluate_shock_hypothesis(rows)
    h3b = _evaluate_halftime_nonscore_hypothesis(
        rows,
        l2_lambda=l2_lambda,
        min_model_edge_bps=min_model_edge_bps,
    )

    # Objective falsification flags: require OOS z_vs_eff_cost >= 1.96 and positive net return
    def _passes_oos(arm: dict[str, Any] | None) -> bool:
        if not arm or int(arm.get("trades") or 0) < 15:
            return False
        return (
            float(arm.get("binomial_z_vs_eff_cost") or 0.0) >= 1.96
            and float(arm.get("net_return_bps") or 0.0) > 0.0
        )

    h3a_oos_passed = any(
        _passes_oos(h3a["late_40pct_oos"][th][arm_name])
        for th in ("ge_400bps", "ge_600bps", "ge_800bps")
        for arm_name in ("follow_shock_lag1m_poly_v2_fee", "fade_shock_lag1m_poly_v2_fee")
    )
    h3b_oos_passed = (
        _passes_oos(h3b["zero_fit_priors_late_40pct_oos"]["fade_3pt_luck_ge_6pts_poly_v2_fee"])
        or _passes_oos(h3b["zero_fit_priors_late_40pct_oos"]["fade_key_foul_trouble_ge_1_poly_v2_fee"])
        or (
            h3b["train_fitted_nonscore_residual_oos"].get("status") == "evaluated"
            and float(h3b["train_fitted_nonscore_residual_oos"].get("oos_brier_skill_vs_market") or 0.0) > 0.005
            and _passes_oos(h3b["train_fitted_nonscore_residual_oos"].get("oos_real_ask_poly_v2_fee"))
        )
    )

    body = {
        "schema_version": ALPHA_REPORT_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "data_fidelity": KALSHI_STUDY_FIDELITY,
        "dataset_path": str(dataset_path),
        "dataset_sha256": dataset_sha256,
        "date_range": [dates[0], dates[-1]],
        "total_games": len(rows),
        "halftime_games": h3b["n_halftime_games_total"],
        "pregame_shock_games": h3a["n_shock_games_total"],
        "pit_violations": pit_violations,
        "hypothesis_3a_pregame_shock": h3a,
        "hypothesis_3b_halftime_nonscore": h3b,
        "hypothesis_3a_oos_passed": h3a_oos_passed,
        "hypothesis_3b_oos_passed": h3b_oos_passed,
        "falsified": (not h3a_oos_passed) and (not h3b_oos_passed),
    }
    report_sha256 = sha256_jcs_value(body)
    return {**body, "report_sha256": report_sha256}
