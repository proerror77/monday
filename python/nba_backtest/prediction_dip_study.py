"""Strict-PIT NBA Outcome Prediction Model & Trailing Dip-Buying Study.

Implements an independent pre-game NBA outcome predictor (strictly PIT season-to-date
MOV Elo, rolling net margin, schedule rest/B2B fatigue, and walk-forward L2 logistic
regression) benchmarked head-to-head against Kalshi pre-game closing odds, and tests
two trailing in-play dip-buying execution modes when a predicted favorite falls behind:

  1. Intermission Real-Ask Taker (Polymarket V2 0.05 & Kalshi 0.07 fees)
  2. Pre-Game Passive Zero-Fee Limit-Bid Trade-Through Proxy
     (explicitly stamped `LIMIT_FILL_UPPER_BOUND_NO_QUEUE_PRIORITY`: requires strict
     1-cent trade-through `ask_low <= limit_px - 0.01` during Q1-Q3, compared against
     an unguided market-favorite control arm).

Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`).
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import json
import math
import urllib.parse
from collections import Counter, defaultdict, deque
from pathlib import Path
from typing import Any

from .alpha_study import (
    _evaluate_trade_list,
    _fit_l2_logistic_residual,
    _logit,
    _sigmoid,
)
from .historical import _iter_dates, _parse_iso_to_utc_s
from .inplay import DEAD_BALL_BUFFER_SECS, extract_dead_ball_checkpoints
from .kalshi_study import (
    KALSHI_TAKER_FEE_RATE,
    POLYMARKET_V2_TAKER_FEE_RATE,
    _parse_kalshi_candle_quotes,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    build_kalshi_nba_event_ticker,
    is_valid_prob,
    normalize_espn_team_abbr,
    sha256_jcs_value,
)

PREDICTION_DIP_ROW_SCHEMA = "monday.nba_prediction_dip_row.v1"
PREDICTION_DIP_REPORT_SCHEMA = "monday.nba_prediction_dip_report.v1"
PREDICTION_DIP_FIDELITY = "KALSHI_1M_TOP_OF_BOOK_TRADE_THROUGH_PROXY_NO_L2_QUEUE"

ELO_BASE = 1500.0
ELO_HOME_ADV = 70.0
ELO_K_BASE = 20.0
B2B_LOGIT_PENALTY = 0.14  # Zero-fit NBA back-to-back fatigue prior (~3.5% win-prob at 50%)


def _elo_win_prob(away_elo: float, home_elo: float, *, home_adv: float = ELO_HOME_ADV) -> float:
    return 1.0 / (1.0 + 10.0 ** ((home_elo + home_adv - away_elo) / 400.0))


def _update_mov_elo(
    away_elo: float,
    home_elo: float,
    *,
    away_score: int,
    home_score: int,
    k_base: float = ELO_K_BASE,
    home_adv: float = ELO_HOME_ADV,
) -> tuple[float, float]:
    """FiveThirtyEight-style Margin-of-Victory NBA Elo update."""
    p_away = _elo_win_prob(away_elo, home_elo, home_adv=home_adv)
    away_won = away_score > home_score
    actual_away = 1.0 if away_won else 0.0
    mov = abs(away_score - home_score)
    elo_diff_winner = (away_elo - (home_elo + home_adv)) if away_won else ((home_elo + home_adv) - away_elo)
    mov_mult = math.log(mov + 1.0) * (2.2 / (elo_diff_winner * 0.001 + 2.2))
    mov_mult = max(0.25, min(mov_mult, 3.0))
    delta = k_base * mov_mult * (actual_away - p_away)
    return away_elo + delta, home_elo - delta


def compute_strict_pit_season_features(
    season_games: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Compute strictly PIT pre-game Elo, net margin, and schedule fatigue features.

    Day-batch PIT guarantee: all games on `date_iso` are scored using ONLY completed games
    from strictly earlier calendar days (`prior_date < date_iso`), preventing same-night
    overlapping games from leaking outcomes into features.
    """
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in season_games:
        by_date[str(g["date_iso"])].append(g)

    elos: dict[str, float] = defaultdict(lambda: ELO_BASE)
    season_margins: dict[str, list[int]] = defaultdict(list)
    last10_margins: dict[str, deque[int]] = defaultdict(lambda: deque(maxlen=10))
    last10_wins: dict[str, deque[int]] = defaultdict(lambda: deque(maxlen=10))
    played_dates: dict[str, list[dt.date]] = defaultdict(list)

    enriched: list[dict[str, Any]] = []
    for date_iso in sorted(by_date):
        cur_date = dt.date.fromisoformat(date_iso)
        day_games = sorted(
            by_date[date_iso],
            key=lambda g: (int(g["tipoff_utc_s"]), str(g["ev_id"])),
        )

        # 1. Emit strictly pre-game PIT features BEFORE applying today's game outcomes
        for g in day_games:
            away = g["away_team"]
            home = g["home_team"]
            a_elo = elos[away]
            h_elo = elos[home]
            a_gp = len(season_margins[away])
            h_gp = len(season_margins[home])
            a_s_margin = sum(season_margins[away]) / a_gp if a_gp > 0 else 0.0
            h_s_margin = sum(season_margins[home]) / h_gp if h_gp > 0 else 0.0
            a_l10_m = (
                sum(last10_margins[away]) / len(last10_margins[away])
                if last10_margins[away]
                else 0.0
            )
            h_l10_m = (
                sum(last10_margins[home]) / len(last10_margins[home])
                if last10_margins[home]
                else 0.0
            )
            a_l10_w = (
                sum(last10_wins[away]) / len(last10_wins[away]) if last10_wins[away] else 0.5
            )
            h_l10_w = (
                sum(last10_wins[home]) / len(last10_wins[home]) if last10_wins[home] else 0.5
            )

            def _rest_stats(team: str) -> tuple[int, int, int]:
                dates = played_dates[team]
                if not dates:
                    return 3, 0, 0
                delta_days = (cur_date - dates[-1]).days
                rest = max(1, min(delta_days, 5))
                is_b2b = 1 if delta_days == 1 else 0
                games_4d = sum(1 for d in dates if 1 <= (cur_date - d).days <= 3)
                return rest, is_b2b, games_4d

            a_rest, a_b2b, a_4d = _rest_stats(away)
            h_rest, h_b2b, h_4d = _rest_stats(home)

            elo_prob_away = _elo_win_prob(a_elo, h_elo)
            # Zero-fit Elo + B2B fatigue prior
            zero_fit_away_prob = _sigmoid(
                _logit(elo_prob_away) - B2B_LOGIT_PENALTY * float(a_b2b - h_b2b)
            )

            enriched.append(
                {
                    **g,
                    "features": {
                        "away_elo": round(a_elo, 3),
                        "home_elo": round(h_elo, 3),
                        "elo_diff": round(a_elo - h_elo, 3),
                        "elo_away_prob": round(elo_prob_away, 6),
                        "zero_fit_away_prob": round(zero_fit_away_prob, 6),
                        "away_games_played": a_gp,
                        "home_games_played": h_gp,
                        "season_margin_diff": round(a_s_margin - h_s_margin, 4),
                        "last10_margin_diff": round(a_l10_m - h_l10_m, 4),
                        "last10_win_pct_diff": round(a_l10_w - h_l10_w, 4),
                        "away_rest_days": a_rest,
                        "home_rest_days": h_rest,
                        "rest_days_diff": a_rest - h_rest,
                        "away_is_b2b": a_b2b,
                        "home_is_b2b": h_b2b,
                        "b2b_diff": a_b2b - h_b2b,
                        "fatigue_4d_diff": a_4d - h_4d,
                    },
                }
            )

        # 2. Batch-update ratings after all games on `date_iso` are scored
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
            margin_a = a_sc - h_sc
            season_margins[away].append(margin_a)
            season_margins[home].append(-margin_a)
            last10_margins[away].append(margin_a)
            last10_margins[home].append(-margin_a)
            last10_wins[away].append(1 if a_sc > h_sc else 0)
            last10_wins[home].append(1 if h_sc > a_sc else 0)
            played_dates[away].append(cur_date)
            played_dates[home].append(cur_date)

    return enriched


def _parse_candle_extremes(cand: dict[str, Any]) -> tuple[int, float | None, float | None] | None:
    """Return `(end_period_ts, ask_low, bid_high)` for conservative trade-through fill checks."""
    end_ts = cand.get("end_period_ts")
    if not isinstance(end_ts, int):
        return None
    ask_low_raw = (cand.get("yes_ask") or {}).get("low_dollars")
    bid_high_raw = (cand.get("yes_bid") or {}).get("high_dollars")
    ask_low = None
    bid_high = None
    if ask_low_raw is not None:
        try:
            v = float(ask_low_raw)
            if math.isfinite(v) and 0.01 <= v <= 0.99:
                ask_low = round(v, 6)
        except (TypeError, ValueError):
            pass
    if bid_high_raw is not None:
        try:
            v = float(bid_high_raw)
            if math.isfinite(v) and 0.01 <= v <= 0.99:
                bid_high = round(v, 6)
        except (TypeError, ValueError):
            pass
    if ask_low is None and bid_high is None:
        return None
    return (end_ts, ask_low, bid_high)


def _enrich_game_with_kalshi_and_intermissions(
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

    # 2. Fetch ESPN Summary PBP for Q1/Halftime/Q3 intermissions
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
    sched_cps = [cp for cp in all_cps if cp["regime"] in ("halftime", "quarter_break")]
    q3_cps = [cp for cp in sched_cps if int(cp["period"]) == 3]
    q3_end_s: int | None = max((int(cp["window_end_s"]) for cp in q3_cps), default=None)
    if q3_end_s is None:
        # Derive verified Q3 end wallclock strictly from ESPN PBP only when Q3 and Q4 plays exist
        plays = summ.get("plays") or []
        q3_wcs = [
            wc
            for p in plays
            if (p.get("period") or {}).get("number") == 3
            and isinstance(p.get("wallclock"), str)
            and (wc := _parse_iso_to_utc_s(p["wallclock"])) is not None
        ]
        has_q4 = any((p.get("period") or {}).get("number") == 4 for p in plays)
        if q3_wcs and has_q4:
            q3_end_s = max(q3_wcs)

    # 3. Single Kalshi 1m candlestick fetch covering T-1h through verified end of Q3 + 15m
    fetch_start = tipoff_ts - 3600
    latest_cp_end = max((int(cp["window_end_s"]) for cp in sched_cps), default=tipoff_ts + 7200)
    fetch_end = max(
        (q3_end_s + 900) if q3_end_s is not None else latest_cp_end + 900,
        latest_cp_end + 900,
    )
    url = (
        f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
        f"markets/{away_ticker}/candlesticks?"
        + urllib.parse.urlencode(
            {
                "start_ts": str(fetch_start),
                "end_ts": str(fetch_end),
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

    # Pre-game closing quote strictly <= tipoff - 180s
    pre_cutoff = tipoff_ts - 180
    pre_quotes = [q for q in quote_pts if q[0] <= pre_cutoff]
    if not pre_quotes:
        return None, {"event_ticker": event_ticker, "reason": "missing_pre_tipoff_quote"}
    pre_ts, pre_bid, pre_ask, pre_mid = pre_quotes[-1]

    # Intermission real top-of-book quotes (Q1, Halftime, Q3)
    intermissions: list[dict[str, Any]] = []
    for cp in sched_cps:
        in_win = [q for q in quote_pts if cp["window_start_s"] <= q[0] <= cp["window_end_s"]]
        if not in_win:
            continue
        k_ts, k_bid, k_ask, k_mid = in_win[0]
        intermissions.append(
            {
                "regime": cp["regime"],
                "period": int(cp["period"]),
                "score_diff": int(cp["score_diff"]),
                "window_start_s": int(cp["window_start_s"]),
                "window_end_s": int(cp["window_end_s"]),
                "kalshi_live_candle_end_ts": k_ts,
                "kalshi_away_bid": k_bid,
                "kalshi_away_ask": k_ask,
                "kalshi_away_mid": k_mid,
            }
        )

    # In-play Q1-Q3 live extremes for conservative passive limit-bid trade-through check:
    # fail closed (None) whenever a verified Q3 boundary timestamp is unavailable.
    inplay_ask_lows: list[float] = []
    inplay_bid_highs: list[float] = []
    if q3_end_s is not None and q3_end_s > tipoff_ts + 180:
        for c in raw_candles:
            ex = _parse_candle_extremes(c)
            if ex is None:
                continue
            ts, ask_low, bid_high = ex
            if (tipoff_ts + 180) <= ts <= q3_end_s:
                if ask_low is not None:
                    inplay_ask_lows.append(ask_low)
                if bid_high is not None:
                    inplay_bid_highs.append(bid_high)

    min_away_ask_low = min(inplay_ask_lows) if inplay_ask_lows else None
    # On Kalshi unified binary book, HOME ask = 1 - AWAY bid, so min HOME ask = 1 - max AWAY bid
    min_home_ask_low = round(1.0 - max(inplay_bid_highs), 6) if inplay_bid_highs else None

    return (
        {
            "schema_version": PREDICTION_DIP_ROW_SCHEMA,
            "data_fidelity": PREDICTION_DIP_FIDELITY,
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
            "inplay_q1_q3_min_away_ask_low": min_away_ask_low,
            "inplay_q1_q3_min_home_ask_low": min_home_ask_low,
            "intermissions": intermissions,
            "features": game["features"],
        },
        None,
    )


def fetch_season_prediction_dip_dataset(
    season_start_date: str,
    eval_start_date: str,
    end_date: str,
    out_path: Path,
    *,
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch full regular-season ESPN games for PIT Elo/fatigue + Kalshi data on eval window."""
    season_games: list[dict[str, Any]] = []
    for date_iso in _iter_dates(season_start_date, end_date):
        compact = date_iso.replace("-", "")
        sb = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
        )
        for ev in sb.get("events") or []:
            season_type = (ev.get("season") or {}).get("type")
            if season_type not in (2, 3):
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
            winner = away_team if a_sc > h_sc else home_team
            ev_id = str(ev.get("id") or "").strip()
            if not ev_id:
                continue
            season_games.append(
                {
                    "date_iso": date_iso,
                    "ev_id": ev_id,
                    "away_team": away_team,
                    "home_team": home_team,
                    "winner_team": winner,
                    "final_away_score": a_sc,
                    "final_home_score": h_sc,
                    "tipoff_utc_s": tipoff_ts,
                }
            )

    pit_games = compute_strict_pit_season_features(season_games)
    eval_candidates = [g for g in pit_games if eval_start_date <= g["date_iso"] <= end_date]

    rows: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [
            pool.submit(
                _enrich_game_with_kalshi_and_intermissions,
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
        "schema_version": "monday.nba_prediction_dip_fetch_manifest.v1",
        "data_fidelity": PREDICTION_DIP_FIDELITY,
        "season_start_date": season_start_date,
        "eval_date_range": [eval_start_date, end_date],
        "regular_season_games_indexed": len(pit_games),
        "eval_candidates": len(eval_candidates),
        "games_written": len(rows),
        "games_skipped": len(skipped),
        "skip_reasons": dict(Counter(str(s.get("reason", "unknown")).split(":")[0] for s in skipped)),
        "dataset_path": str(out_path),
    }


def _score_forecast_series(
    preds: list[float],
    market_probs: list[float],
    outcomes: list[float],
) -> dict[str, Any]:
    if not preds:
        return {"n": 0, "brier": None, "market_brier": None, "brier_skill_vs_market": None, "log_loss": None, "accuracy": None}
    n = len(preds)
    brier = sum((p - y) ** 2 for p, y in zip(preds, outcomes)) / n
    mkt_brier = sum((m - y) ** 2 for m, y in zip(market_probs, outcomes)) / n
    skill = (mkt_brier - brier) / mkt_brier if mkt_brier > 0.0 else 0.0
    ll = 0.0
    acc = 0
    for p, y in zip(preds, outcomes):
        cp = min(max(p, 1e-6), 1.0 - 1e-6)
        ll += -(y * math.log(cp) + (1.0 - y) * math.log(1.0 - cp))
        if (p >= 0.5 and y == 1.0) or (p < 0.5 and y == 0.0):
            acc += 1
    return {
        "n": n,
        "brier": round(brier, 6),
        "market_brier": round(mkt_brier, 6),
        "brier_skill_vs_market": round(skill, 6),
        "log_loss": round(ll / n, 6),
        "accuracy": round(acc / n, 4),
    }


def _evaluate_passive_limit_arm(
    rows_with_preds: list[tuple[dict[str, Any], float]],
    *,
    select_side_fn: Any,
    drop_bps: float,
    fixed_stake_usd: float = 100.0,
) -> dict[str, Any]:
    """Evaluate zero-fee pre-game passive limit-bid dip-buying with strict 1c trade-through fill.

    Stamped `LIMIT_FILL_UPPER_BOUND_NO_QUEUE_PRIORITY`: filled ONLY when live Q1-Q3 `ask_low`
    strictly trades through `limit_px - 0.01`, with zero Maker fee (`fee_rate=0.0`).
    """
    eligible = 0
    trades: list[dict[str, Any]] = []
    drop_prob = drop_bps / 10_000.0

    for r, pred_away in rows_with_preds:
        buy_away = select_side_fn(r, pred_away)
        if buy_away is None:
            continue
        min_ask_low = (
            r.get("inplay_q1_q3_min_away_ask_low")
            if buy_away
            else r.get("inplay_q1_q3_min_home_ask_low")
        )
        if min_ask_low is None:
            continue
        eligible += 1
        pre_mid = float(r["pregame_away_mid"]) if buy_away else (1.0 - float(r["pregame_away_mid"]))
        limit_px = round(math.floor(round((pre_mid - drop_prob) * 100.0, 6)) / 100.0, 2)
        if not (0.05 <= limit_px <= 0.90):
            continue
        # Strict 1-cent trade-through: ask_low <= limit_px - 0.01
        if float(min_ask_low) <= (limit_px - 0.01 + 1e-9):
            won = (r["winner_team"] == r["away_team"]) if buy_away else (r["winner_team"] == r["home_team"])
            trades.append(
                {
                    "poly_slug": r["poly_slug"],
                    "settled_utc_ms": r["settled_utc_ms"],
                    "entry_ask": limit_px,
                    "fair_prob": pred_away if buy_away else (1.0 - pred_away),
                    "won": won,
                    "fixed_stake_usd": fixed_stake_usd,
                }
            )

    summary = _evaluate_trade_list(trades, fee_rate=0.0)
    return {
        "fill_model": "LIMIT_FILL_UPPER_BOUND_NO_QUEUE_PRIORITY_STRICT_1C_TRADE_THROUGH",
        "drop_bps": int(drop_bps),
        "eligible_games": eligible,
        "fill_rate": round(summary["trades"] / eligible, 4) if eligible > 0 else 0.0,
        **summary,
    }


def _evaluate_intermission_dip_taker_arm(
    rows_with_preds: list[tuple[dict[str, Any], float]],
    *,
    select_side_fn: Any,
    min_deficit_pts: int = 4,
    periods: tuple[int, ...] = (1, 2),
    fee_rate: float = POLYMARKET_V2_TAKER_FEE_RATE,
    fixed_stake_usd: float = 100.0,
) -> dict[str, Any]:
    """Evaluate real-ask Taker dip-buying when selected team trails at Q1/Halftime."""
    trades: list[dict[str, Any]] = []
    for r, pred_away in rows_with_preds:
        buy_away = select_side_fn(r, pred_away)
        if buy_away is None:
            continue
        for im in r.get("intermissions") or []:
            if int(im["period"]) not in periods:
                continue
            sd = int(im["score_diff"])  # away - home
            trailing = (sd <= -min_deficit_pts) if buy_away else (sd >= min_deficit_pts)
            if not trailing:
                continue
            ask = (
                round(float(im["kalshi_away_ask"]), 6)
                if buy_away
                else round(1.0 - float(im["kalshi_away_bid"]), 6)
            )
            if not is_valid_prob(ask):
                continue
            won = (r["winner_team"] == r["away_team"]) if buy_away else (r["winner_team"] == r["home_team"])
            trades.append(
                {
                    "poly_slug": r["poly_slug"],
                    "settled_utc_ms": r["settled_utc_ms"],
                    "entry_ask": ask,
                    "fair_prob": pred_away if buy_away else (1.0 - pred_away),
                    "won": won,
                    "fixed_stake_usd": fixed_stake_usd,
                }
            )
            break  # Earliest qualifying intermission per game
    return _evaluate_trade_list(trades, fee_rate=fee_rate)


def run_prediction_and_dip_study(
    dataset_path: Path,
    *,
    min_train_games: int = 80,
    l2_lambda: float = 10.0,
) -> dict[str, Any]:
    """Run expanding-window strict-PIT NBA outcome prediction & trailing dip-buying evaluation."""
    raw_bytes = dataset_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})
    rows: list[dict[str, Any]] = []
    pit_violations = 0

    for line in raw_bytes.decode("utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        r = json.loads(s)
        if r.get("schema_version") != PREDICTION_DIP_ROW_SCHEMA:
            raise ValueError(f"Unsupported schema_version: {r.get('schema_version')}")
        tip = int(r["tipoff_utc_s"])
        if int(r["pregame_candle_end_ts"]) > tip - 180:
            pit_violations += 1
            continue
        intermission_pit_bad = any(
            int(im["kalshi_live_candle_end_ts"]) > int(im["window_end_s"])
            for im in (r.get("intermissions") or [])
        )
        if intermission_pit_bad:
            pit_violations += 1
            continue
        rows.append(r)

    if not rows:
        raise ValueError(f"No valid rows in {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    dates = sorted({r["date_iso"] for r in rows})
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        by_date[r["date_iso"]].append(r)

    feat_keys = ["elo_diff", "season_margin_diff", "last10_margin_diff", "rest_days_diff", "b2b_diff"]

    # Walk-forward expanding window by calendar date (strictly settled prior games only!)
    oos_rows: list[dict[str, Any]] = []
    oos_market: list[float] = []
    oos_outcomes: list[float] = []
    oos_zero_fit_elo: list[float] = []
    oos_fund_lr: list[float] = []
    oos_mkt_plus_fund: list[float] = []
    convergence_failures = 0

    prior_settled: list[dict[str, Any]] = []
    for d in dates:
        day_rows = by_date[d]
        first_day_tip_ms = min(int(r["tipoff_utc_s"]) * 1000 for r in day_rows)
        train_pool = [r for r in prior_settled if int(r["settled_utc_ms"]) <= first_day_tip_ms]

        if len(train_pool) >= min_train_games:
            means: dict[str, float] = {}
            stds: dict[str, float] = {}
            for k in feat_keys:
                vals = [float(r["features"][k]) for r in train_pool]
                mu = sum(vals) / len(vals)
                var = sum((v - mu) ** 2 for v in vals) / len(vals)
                means[k] = mu
                stds[k] = math.sqrt(var) if var > 1e-12 else 1.0

            def _vec(r: dict[str, Any]) -> list[float]:
                return [1.0] + [(float(r["features"][k]) - means[k]) / stds[k] for k in feat_keys]

            x_tr = [_vec(r) for r in train_pool]
            y_tr = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in train_pool]
            zero_off = [0.0] * len(train_pool)
            mkt_off = [_logit(float(r["pregame_away_mid"])) for r in train_pool]

            w_fund, ok_fund = _fit_l2_logistic_residual(x_tr, zero_off, y_tr, l2_lambda=l2_lambda)
            w_res, ok_res = _fit_l2_logistic_residual(x_tr, mkt_off, y_tr, l2_lambda=l2_lambda)
            if not ok_fund or not ok_res:
                convergence_failures += 1
            else:
                for r in day_rows:
                    xv = _vec(r)
                    p_mkt = float(r["pregame_away_mid"])
                    p_elo = float(r["features"]["zero_fit_away_prob"])
                    p_fund = _sigmoid(sum(wj * xj for wj, xj in zip(w_fund, xv)))
                    p_comb = _sigmoid(_logit(p_mkt) + sum(wj * xj for wj, xj in zip(w_res, xv)))
                    y = 1.0 if r["winner_team"] == r["away_team"] else 0.0

                    oos_rows.append(r)
                    oos_market.append(p_mkt)
                    oos_outcomes.append(y)
                    oos_zero_fit_elo.append(p_elo)
                    oos_fund_lr.append(p_fund)
                    oos_mkt_plus_fund.append(p_comb)

        prior_settled.extend(day_rows)

    forecast_bench = {
        "oos_games": len(oos_rows),
        "convergence_failures": convergence_failures,
        "kalshi_pregame_close": _score_forecast_series(oos_market, oos_market, oos_outcomes),
        "pure_elo_b2b_zero_fit": _score_forecast_series(oos_zero_fit_elo, oos_market, oos_outcomes),
        "fundamental_lr_walkforward": _score_forecast_series(oos_fund_lr, oos_market, oos_outcomes),
        "market_plus_fundamental_walkforward": _score_forecast_series(
            oos_mkt_plus_fund, oos_market, oos_outcomes
        ),
    }

    # Build paired (row, pred_away) lists for dip-buying evaluation
    elo_pairs = list(zip(oos_rows, oos_zero_fit_elo))
    fund_pairs = list(zip(oos_rows, oos_fund_lr))
    comb_pairs = list(zip(oos_rows, oos_mkt_plus_fund))
    mkt_pairs = list(zip(oos_rows, oos_market))

    def _sel_fav(min_prob: float) -> Any:
        def fn(r: dict[str, Any], pred_away: float) -> bool | None:
            if pred_away >= min_prob:
                return True
            if (1.0 - pred_away) >= min_prob:
                return False
            return None
        return fn

    def _sel_model_alpha(min_alpha: float) -> Any:
        def fn(r: dict[str, Any], pred_away: float) -> bool | None:
            mkt = float(r["pregame_away_mid"])
            if (pred_away - mkt) >= min_alpha:
                return True
            if ((1.0 - pred_away) - (1.0 - mkt)) >= min_alpha:
                return False
            return None
        return fn

    dip_taker_q1_ht = {
        "control_market_fav_ge60_poly_v2": _evaluate_intermission_dip_taker_arm(
            mkt_pairs, select_side_fn=_sel_fav(0.60), min_deficit_pts=4, periods=(1, 2)
        ),
        "elo_fav_ge60_poly_v2": _evaluate_intermission_dip_taker_arm(
            elo_pairs, select_side_fn=_sel_fav(0.60), min_deficit_pts=4, periods=(1, 2)
        ),
        "fundamental_lr_fav_ge60_poly_v2": _evaluate_intermission_dip_taker_arm(
            fund_pairs, select_side_fn=_sel_fav(0.60), min_deficit_pts=4, periods=(1, 2)
        ),
        "fundamental_lr_alpha_ge300bps_poly_v2": _evaluate_intermission_dip_taker_arm(
            fund_pairs, select_side_fn=_sel_model_alpha(0.03), min_deficit_pts=4, periods=(1, 2)
        ),
        "market_plus_fund_alpha_ge150bps_poly_v2": _evaluate_intermission_dip_taker_arm(
            comb_pairs, select_side_fn=_sel_model_alpha(0.015), min_deficit_pts=4, periods=(1, 2)
        ),
    }

    dip_passive_limit_zero_fee = {}
    for drop_bps in (600.0, 1000.0, 1500.0):
        key = f"drop_{int(drop_bps)}bps"
        dip_passive_limit_zero_fee[key] = {
            "control_market_fav_ge60": _evaluate_passive_limit_arm(
                mkt_pairs, select_side_fn=_sel_fav(0.60), drop_bps=drop_bps
            ),
            "elo_fav_ge60": _evaluate_passive_limit_arm(
                elo_pairs, select_side_fn=_sel_fav(0.60), drop_bps=drop_bps
            ),
            "fundamental_lr_fav_ge60": _evaluate_passive_limit_arm(
                fund_pairs, select_side_fn=_sel_fav(0.60), drop_bps=drop_bps
            ),
            "fundamental_lr_alpha_ge300bps": _evaluate_passive_limit_arm(
                fund_pairs, select_side_fn=_sel_model_alpha(0.03), drop_bps=drop_bps
            ),
            "market_plus_fund_alpha_ge150bps": _evaluate_passive_limit_arm(
                comb_pairs, select_side_fn=_sel_model_alpha(0.015), drop_bps=drop_bps
            ),
        }

    # Objective pass gates (withhold falsification verdict when no OOS evaluation ran)
    has_oos = len(oos_rows) > 0
    evaluation_status = "evaluated" if has_oos else "insufficient_oos_evidence"
    pred_beats_market = has_oos and any(
        (forecast_bench[m]["brier_skill_vs_market"] or -1.0) > 0.005
        for m in ("pure_elo_b2b_zero_fit", "fundamental_lr_walkforward", "market_plus_fundamental_walkforward")
    )
    taker_dip_passed = has_oos and any(
        int(arm["trades"]) >= 20
        and float(arm["binomial_z_vs_eff_cost"] or 0.0) >= 1.96
        and float(arm["net_return_bps"] or 0.0) > 0.0
        for name, arm in dip_taker_q1_ht.items()
        if not name.startswith("control_")
    )
    passive_dip_beats_control = False
    if has_oos:
        for drop_key, arms in dip_passive_limit_zero_fee.items():
            ctrl_z = float(arms["control_market_fav_ge60"]["binomial_z_vs_ask"] or 0.0)
            for name, arm in arms.items():
                if name.startswith("control_"):
                    continue
                if (
                    int(arm["trades"]) >= 20
                    and float(arm["binomial_z_vs_ask"] or 0.0) >= 1.96
                    and float(arm["binomial_z_vs_ask"] or 0.0) > ctrl_z
                    and float(arm["net_return_bps"] or 0.0) > 0.0
                ):
                    passive_dip_beats_control = True

    falsified_verdict: bool | None = (
        ((not pred_beats_market) and (not taker_dip_passed) and (not passive_dip_beats_control))
        if has_oos
        else None
    )

    body = {
        "schema_version": PREDICTION_DIP_REPORT_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "data_fidelity": PREDICTION_DIP_FIDELITY,
        "evaluation_status": evaluation_status,
        "dataset_path": str(dataset_path),
        "dataset_sha256": dataset_sha256,
        "date_range": [dates[0], dates[-1]],
        "total_games": len(rows),
        "oos_games": len(oos_rows),
        "pit_violations": pit_violations,
        "pregame_forecast_benchmark": forecast_bench,
        "trailing_dip_intermission_taker_q1_ht": dip_taker_q1_ht,
        "trailing_dip_passive_limit_zero_fee_proxy": dip_passive_limit_zero_fee,
        "predictor_beats_market_oos": pred_beats_market,
        "taker_dip_passed_oos": taker_dip_passed,
        "passive_dip_proxy_beats_control_oos": passive_dip_beats_control,
        "falsified": falsified_verdict,
    }
    report_sha256 = sha256_jcs_value(body)
    return {**body, "report_sha256": report_sha256}
