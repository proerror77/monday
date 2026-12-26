"""Cross-Season (2025-26 Prior -> 2026-27 OOS) NBA Ridge RAPM + Official Injury PDF Study.

Tests whether carrying over a full prior regular season (2025-26, ~1,230 games) of:
  1. Boxscore-Prior Regularized Adjusted Plus-Minus (Ridge RAPM, solved via pure-stdlib
     Conjugate Gradient controlling simultaneously for all 10 on-court players and home court),
  2. FiveThirtyEight-style offseason Elo carryover (75% prior Elo + 25% 1500), and
  3. ~900+ strict-PIT 2025-26 pre-game outcome training rows (with real 2025-26 official
     NBA Injury Report PDFs — supporting both pre-Dec 2025 `HHPM.pdf` and post-Dec 2025
     `HH_MMPM.pdf` URLs)
reduces parameter variance and improves 2026-27 OOS Brier vs single-season baselines and
Kalshi pre-game closing (`T-3m`) / `T-1h` markets.

Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`).
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import json
import math
import threading
import urllib.parse
from collections import Counter, defaultdict, deque
from pathlib import Path
from typing import Any

from .alpha_study import (
    _fit_l2_logistic_residual,
    _logit,
    _sigmoid,
)
from .historical import _iter_dates, _parse_iso_to_utc_s
from .kalshi_study import (
    KALSHI_TAKER_FEE_RATE,
    POLYMARKET_V2_TAKER_FEE_RATE,
    _parse_kalshi_candle_quotes,
)
from .player_injury_study import (
    ET_TZ,
    MIN_SHRINK_GAMES,
    NBA_INJURY_PDF_BASE,
    PRIOR_GMSC_MINS,
    REPL_GMSC_PER36,
    STATUS_ABSENCE_WEIGHT,
    _evaluate_pregame_taker_arm,
    _fetch_espn_boxscore_for_game,
    _fetch_json_kalshi_polite,
    _fetch_pdf_bytes_https,
    _format_nba_pdf_slot,
    _score_team_injury_snapshot,
    _standardize_fit,
    _vectorize,
    parse_nba_injury_pdf_bytes,
)
from .prediction_dip_study import (
    B2B_LOGIT_PENALTY,
    ELO_BASE,
    _elo_win_prob,
    _score_forecast_series,
    _update_mov_elo,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    build_kalshi_nba_event_ticker,
    normalize_espn_team_abbr,
    sha256_jcs_value,
)

CROSS_SEASON_ROW_SCHEMA = "monday.nba_cross_season_rapm_row.v1"
CROSS_SEASON_REPORT_SCHEMA = "monday.nba_cross_season_rapm_report.v1"
RAPM_PLAYER_TABLE_SCHEMA = "monday.nba_rapm_player_table.v1"
CROSS_SEASON_FIDELITY = "CROSS_SEASON_2025_26_RIDGE_RAPM_X_NBA_OFFICIAL_INJURY_PDF_X_KALSHI_1M"

# Pre-registered zero-fit cross-season domain priors
ELO_OFFSEASON_RETENTION = 0.75
RAPM_OFFSEASON_RETENTION = 0.75
BOXSCORE_OFFSEASON_DECAY = 0.55
BOXSCORE_PRIOR_MIN_CAP = 1000.0
RAPM_RIDGE_LAMBDA = 25.0
RAPM_MARGIN_CAP = 25.0
RAPM_PRIOR_GAME_WEIGHT = 0.55
BOX_BPM_LEAGUE_AVG_GMSC36 = 10.0
BOX_BPM_GMSC_SCALE = 0.65

# Pre-registered point-spread & logit conversion for breaking injury shocks
RAPM_REPLACEMENT_DISCOUNT = 0.32
NBA_LOGIT_PER_POINT = 0.145
MAX_SINGLE_PLAYER_OUT_LOGIT = 0.80


NBA_PDF_30M_SWITCH_DATE = "2025-12-22"  # NBA switched from hourly HHPM.pdf to 30m HH_MMPM.pdf


class CrossSeasonInjuryReportCache:
    """Thread-safe single-flight NBA Injury PDF cache supporting HH_MMPM, legacy HHPM, and disk cache."""

    def __init__(
        self,
        fetch_pdf_fn: Any = _fetch_pdf_bytes_https,
        *,
        cache_dir: Path | None = None,
    ) -> None:
        self._fetch_pdf_fn = fetch_pdf_fn
        self._cache_dir = cache_dir
        if self._cache_dir is not None:
            self._cache_dir.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._slot_locks: dict[tuple[str, str], threading.Lock] = {}
        self._cache: dict[tuple[str, str], dict[str, Any] | None] = {}

    def get_slot(self, date_iso: str, slot: str) -> dict[str, Any] | None:
        key = (date_iso, slot)
        with self._lock:
            if key in self._cache:
                return self._cache[key]
            slot_lock = self._slot_locks.get(key)
            if slot_lock is None:
                slot_lock = threading.Lock()
                self._slot_locks[key] = slot_lock
        with slot_lock:
            with self._lock:
                if key in self._cache:
                    return self._cache[key]
            # Order candidate filenames cleanly by NBA's Dec 22, 2025 format switch to avoid 403 misses
            legacy_slot = slot.replace("_00", "") if "_00" in slot else None
            if date_iso < NBA_PDF_30M_SWITCH_DATE and legacy_slot is not None:
                cand_slots = [legacy_slot, slot]
            elif legacy_slot is not None:
                cand_slots = [slot, legacy_slot]
            else:
                cand_slots = [slot]

            parsed: dict[str, Any] | None = None
            for c_slot in cand_slots:
                fname = f"Injury-Report_{date_iso}_{c_slot}.pdf"
                raw: bytes | None = None
                if self._cache_dir is not None:
                    fpath = self._cache_dir / fname
                    if fpath.exists():
                        raw = fpath.read_bytes()
                if raw is None:
                    url = f"{NBA_INJURY_PDF_BASE}/{fname}"
                    raw = self._fetch_pdf_fn(url)
                    if raw and self._cache_dir is not None:
                        (self._cache_dir / fname).write_bytes(raw)
                if raw:
                    cand = parse_nba_injury_pdf_bytes(raw)
                    if cand.get("published_utc_s") is not None:
                        parsed = cand
                        break
            with self._lock:
                self._cache[key] = parsed
            return parsed

    def find_latest_strict_pit_report(
        self,
        *,
        tipoff_utc_s: int,
        away_team: str,
        home_team: str,
        min_lead_secs: int = 900,
        max_lookback_hours: int = 3,
    ) -> dict[str, Any] | None:
        hard_cutoff = tipoff_utc_s - max(180, int(min_lead_secs))
        target_game_date_et = dt.datetime.fromtimestamp(tipoff_utc_s, tz=ET_TZ).strftime("%m/%d/%Y")
        et_cutoff = dt.datetime.fromtimestamp(hard_cutoff, tz=ET_TZ)
        date_iso_init = et_cutoff.strftime("%Y-%m-%d")
        if date_iso_init < NBA_PDF_30M_SWITCH_DATE:
            # Pre-Dec 22, 2025 reports were published on the hour (:00) only
            cursor = et_cutoff.replace(minute=0, second=0, microsecond=0)
            step_mins = 60
        else:
            floored_min = 30 if et_cutoff.minute >= 30 else 0
            cursor = et_cutoff.replace(minute=floored_min, second=0, microsecond=0)
            step_mins = 30
        steps = max(1, int((max_lookback_hours * 60) // step_mins))
        for _ in range(steps):
            date_iso, slot = _format_nba_pdf_slot(cursor)
            parsed = self.get_slot(date_iso, slot)
            if parsed is not None:
                pub_ts = int(parsed["published_utc_s"])
                if pub_ts <= hard_cutoff:
                    game_rows = [
                        r
                        for r in parsed["rows"]
                        if r["away_team"] == away_team
                        and r["home_team"] == home_team
                        and str(r.get("game_date") or "").strip() == target_game_date_et
                    ]
                    nys_away = any(
                        r["not_yet_submitted"] and r["team_abbr"] == away_team
                        for r in game_rows
                    )
                    nys_home = any(
                        r["not_yet_submitted"] and r["team_abbr"] == home_team
                        for r in game_rows
                    )
                    if not game_rows or nys_away or nys_home:
                        return None
                    return {
                        "pdf_date_iso": date_iso,
                        "pdf_slot": slot,
                        "published_utc_s": pub_ts,
                        "lead_secs_before_tipoff": tipoff_utc_s - pub_ts,
                        "not_yet_submitted_away": False,
                        "not_yet_submitted_home": False,
                        "rows": game_rows,
                    }
            cursor -= dt.timedelta(minutes=step_mins)
        return None


def compute_boxscore_bpm_prior_per48(rec: dict[str, Any]) -> float:
    """Empirical-Bayes Boxscore BPM prior in points per 48 minutes (centered at league avg)."""
    total_min = float(rec.get("total_min", 0.0))
    total_gmsc = float(rec.get("total_gmsc", 0.0))
    if total_min <= 0.0:
        return -1.5
    eb_gmsc36 = (total_gmsc + (PRIOR_GMSC_MINS / 36.0) * REPL_GMSC_PER36) / (
        (total_min + PRIOR_GMSC_MINS) / 36.0
    )
    return BOX_BPM_GMSC_SCALE * (eb_gmsc36 - BOX_BPM_LEAGUE_AVG_GMSC36) * (48.0 / 36.0)


def fit_boxscore_prior_ridge_rapm(
    completed_game_stints: list[dict[str, Any]],
    player_box_stats: dict[str, dict[str, Any]],
    *,
    prior_rapm_center: dict[str, float] | None = None,
    ridge_lambda: float = RAPM_RIDGE_LAMBDA,
    max_cg_iters: int = 80,
) -> tuple[dict[str, float], float]:
    """Solve Boxscore-Prior Ridge RAPM (pts/48m) via pure-stdlib Conjugate Gradient.

    Minimizes:
      sum_g w_g * (h + sum_p x_{g,p} * beta_p - y_g)^2 + lambda * sum_p (beta_p - beta0_p)^2

    By substituting `delta_p = beta_p - beta0_p`, the system reduces to standard SPD Ridge:
      (X^T W X + D) [h, delta] = X^T W (y - X beta0)
    where `D = diag(1e-4, lambda, ..., lambda)` and all operations stay sparse.
    """
    if not completed_game_stints:
        return dict(prior_rapm_center or {}), -2.5

    # Index all players present in stints or boxscore stats
    player_ids: list[str] = sorted(
        set(player_box_stats.keys())
        | set(prior_rapm_center.keys() if prior_rapm_center else set())
        | {p for g in completed_game_stints for p in g["player_weights"]}
    )
    p_to_idx = {p: i + 1 for i, p in enumerate(player_ids)}  # index 0 = home-court intercept (away bias)
    dim = len(player_ids) + 1

    # Compute prior center beta0 (blend decayed prior-season RAPM with current-season boxscore BPM)
    beta0 = [0.0] * dim
    for p, idx in p_to_idx.items():
        box_prior = compute_boxscore_bpm_prior_per48(player_box_stats.get(p, {}))
        if prior_rapm_center and p in prior_rapm_center:
            # Weight current-season boxscore more as player logs minutes
            cur_min = float(player_box_stats.get(p, {}).get("cur_season_min", 0.0))
            w_cur = cur_min / (cur_min + 400.0)
            beta0[idx] = (1.0 - w_cur) * float(prior_rapm_center[p]) + w_cur * box_prior
        else:
            beta0[idx] = box_prior

    # Build sparse game rows: (weight, [(col_idx, val), ...], adjusted_target)
    sparse_rows: list[tuple[float, list[tuple[int, float]], float]] = []
    for g in completed_game_stints:
        w_g = float(g.get("weight", 1.0))
        y_g = max(-RAPM_MARGIN_CAP, min(RAPM_MARGIN_CAP, float(g["margin_away"])))
        cols: list[tuple[int, float]] = [(0, 1.0)]
        prior_pred = 0.0
        for p, x_val in g["player_weights"].items():
            idx = p_to_idx[p]
            cols.append((idx, x_val))
            prior_pred += x_val * beta0[idx]
        sparse_rows.append((w_g, cols, y_g - prior_pred))

    # RHS b = X^T W r_0
    b = [0.0] * dim
    for w_g, cols, resid in sparse_rows:
        wr = w_g * resid
        for idx, xv in cols:
            b[idx] += wr * xv

    def _matvec(v: list[float]) -> list[float]:
        out = [0.0] * dim
        out[0] = 1e-4 * v[0]
        for j in range(1, dim):
            out[j] = ridge_lambda * v[j]
        for w_g, cols, _ in sparse_rows:
            dot = 0.0
            for idx, xv in cols:
                dot += xv * v[idx]
            wd = w_g * dot
            for idx, xv in cols:
                out[idx] += wd * xv
        return out

    # Conjugate Gradient on SPD system A u = b
    u = [0.0] * dim
    r = list(b)
    p_vec = list(r)
    rs_old = sum(ri * ri for ri in r)
    if rs_old > 1e-18:
        for _ in range(max_cg_iters):
            ap = _matvec(p_vec)
            denom = sum(pi * api for pi, api in zip(p_vec, ap))
            if denom <= 1e-18:
                break
            alpha = rs_old / denom
            for j in range(dim):
                u[j] += alpha * p_vec[j]
                r[j] -= alpha * ap[j]
            rs_new = sum(ri * ri for ri in r)
            if rs_new <= 1e-14:
                break
            beta_cg = rs_new / rs_old
            for j in range(dim):
                p_vec[j] = r[j] + beta_cg * p_vec[j]
            rs_old = rs_new

    home_away_intercept = round(u[0], 4)
    rapm_by_player = {p: round(beta0[idx] + u[idx], 4) for p, idx in p_to_idx.items()}
    return rapm_by_player, home_away_intercept


def _score_team_rapm_injury_snapshot(
    team_abbr: str,
    team_roster_minutes: dict[str, dict[str, Any]],
    global_rapm: dict[str, float],
    global_box_stats: dict[str, dict[str, Any]],
    recent_team_rosters: deque[set[str]],
    injury_rows: list[dict[str, Any]],
) -> dict[str, Any]:
    """Compute strictly-PIT RAPM lineup strength & missing/returning impact in NBA pts/game."""
    status_by_player: dict[str, float] = {}
    out_count = 0
    for row in injury_rows:
        if row["team_abbr"] != team_abbr or row.get("not_yet_submitted"):
            continue
        pnorm = row["player_norm"]
        st_l = str(row["status"]).strip().lower()
        w = STATUS_ABSENCE_WEIGHT.get(st_l)
        if w is None or not pnorm:
            continue
        status_by_player[pnorm] = max(status_by_player.get(pnorm, 0.0), w)
        if st_l == "out":
            out_count += 1

    # Union of team's known rotation players + any player explicitly named on tonight's injury report
    # (captures traded/returning players whose prior-season RAPM exists globally!)
    candidate_players = set(team_roster_minutes.keys()) | set(status_by_player.keys())
    n_recent = len(recent_team_rosters)

    total_missing_rapm = 0.0
    newly_missing_rapm = 0.0
    returning_rapm = 0.0
    matched_injured = 0
    available_candidates: list[tuple[float, float]] = []  # (expected_min_avail, rapm_per48)

    for pnorm in candidate_players:
        trec = team_roster_minutes.get(pnorm)
        grec = global_box_stats.get(pnorm)
        # Estimate expected minutes per game when healthy (prefer current team minutes, fall back to global prior)
        if trec and int(trec["gp"]) > 0:
            gp = int(trec["gp"])
            exp_min = (float(trec["total_min"]) / gp) * (gp / (gp + MIN_SHRINK_GAMES))
        elif grec and float(grec.get("eff_gp", 0.0)) > 0.0:
            egp = float(grec["eff_gp"])
            exp_min = (float(grec["total_min"]) / egp) * (egp / (egp + 4.0))
        else:
            exp_min = 0.0
        if exp_min <= 1.0:
            continue

        # Player RAPM in pts per 48m above replacement (shift replacement floor to -2.0 so positive = value over replacement)
        rapm48 = float(global_rapm.get(pnorm, -2.0))
        vor_per_game = max(0.0, rapm48 + 2.0) * (exp_min / 48.0)

        abs_w = status_by_player.get(pnorm, 0.0)
        avail_w = 1.0 - abs_w
        if n_recent > 0:
            recent_frac = sum(1 for rset in recent_team_rosters if pnorm in rset) / n_recent
        else:
            recent_frac = 0.5

        if abs_w > 0.0:
            matched_injured += 1
            total_missing_rapm += abs_w * vor_per_game
            newly_missing_rapm += abs_w * vor_per_game * recent_frac

        if vor_per_game >= 1.2 and n_recent >= 2 and recent_frac <= 0.6 and abs_w <= 0.15:
            returning_rapm += avail_w * vor_per_game * (1.0 - recent_frac)

        if avail_w > 0.05:
            available_candidates.append((exp_min * avail_w, rapm48))

    # Minute-weighted top-9 available rotation net rating (in NBA points per 48-minute game)
    available_candidates.sort(key=lambda t: t[0], reverse=True)
    top9 = available_candidates[:9]
    sum_min = sum(m for m, _ in top9)
    if sum_min > 0.0:
        # Allocate 240 team minutes proportionally across top-9 available rotation (capped at realistic 40m/player)
        scale = 240.0 / sum_min
        avail_rapm_pts = sum(min(40.0, m * scale) * (r48 / 48.0) for m, r48 in top9)
    else:
        avail_rapm_pts = -10.0

    return {
        "available_roster_rapm_pts": round(avail_rapm_pts, 4),
        "total_missing_rapm_pts": round(total_missing_rapm, 4),
        "newly_missing_rapm_pts": round(newly_missing_rapm, 4),
        "returning_rapm_pts": round(returning_rapm, 4),
        "out_count": out_count,
        "matched_injured_players": matched_injured,
    }


def _fetch_season_scoreboard_games(
    start_date: str,
    end_date: str,
    *,
    season_label: str,
    fetch_fn: Any,
) -> list[dict[str, Any]]:
    games: list[dict[str, Any]] = []
    for date_iso in _iter_dates(start_date, end_date):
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
            ev_id = str(ev.get("id") or "").strip()
            if not ev_id:
                continue
            games.append(
                {
                    "season": season_label,
                    "date_iso": date_iso,
                    "ev_id": ev_id,
                    "away_team": away_team,
                    "home_team": home_team,
                    "winner_team": away_team if a_sc > h_sc else home_team,
                    "final_away_score": a_sc,
                    "final_home_score": h_sc,
                    "tipoff_utc_s": tipoff_ts,
                }
            )
    return games


def _build_stint_entry(
    game: dict[str, Any],
    bmap: dict[str, list[dict[str, Any]]],
    *,
    weight: float,
) -> dict[str, Any] | None:
    away = game["away_team"]
    home = game["home_team"]
    p_weights: dict[str, float] = {}
    for p in bmap.get(away) or []:
        m = float(p["minutes"])
        if m > 0.0:
            p_weights[p["player_norm"]] = p_weights.get(p["player_norm"], 0.0) + (m / 48.0)
    for p in bmap.get(home) or []:
        m = float(p["minutes"])
        if m > 0.0:
            p_weights[p["player_norm"]] = p_weights.get(p["player_norm"], 0.0) - (m / 48.0)
    if not p_weights:
        return None
    return {
        "weight": weight,
        "margin_away": int(game["final_away_score"]) - int(game["final_home_score"]),
        "player_weights": p_weights,
    }


def _enrich_prior_train_game(
    task: dict[str, Any],
    *,
    injury_cache: CrossSeasonInjuryReportCache,
) -> tuple[dict[str, Any] | None, str | None]:
    g = task["game"]
    tipoff_ts = int(g["tipoff_utc_s"])
    away = g["away_team"]
    home = g["home_team"]
    pretip_pdf = injury_cache.find_latest_strict_pit_report(
        tipoff_utc_s=tipoff_ts,
        away_team=away,
        home_team=home,
        min_lead_secs=900,
    )
    if pretip_pdf is None:
        return None, "missing_prior_season_pit_pdf"

    a_rapm = _score_team_rapm_injury_snapshot(
        away,
        task["away_team_mins"],
        task["global_rapm"],
        task["global_box"],
        task["away_recent"],
        pretip_pdf["rows"],
    )
    h_rapm = _score_team_rapm_injury_snapshot(
        home,
        task["home_team_mins"],
        task["global_rapm"],
        task["global_box"],
        task["home_recent"],
        pretip_pdf["rows"],
    )
    feats = {
        **task["cross_team_feats"],
        "available_roster_rapm_diff": round(
            a_rapm["available_roster_rapm_pts"] - h_rapm["available_roster_rapm_pts"], 4
        ),
        "net_missing_rapm_diff": round(
            h_rapm["total_missing_rapm_pts"] - a_rapm["total_missing_rapm_pts"], 4
        ),
        "net_newly_missing_rapm_diff": round(
            h_rapm["newly_missing_rapm_pts"] - a_rapm["newly_missing_rapm_pts"], 4
        ),
        "net_returning_rapm_diff": round(
            a_rapm["returning_rapm_pts"] - h_rapm["returning_rapm_pts"], 4
        ),
        "away_matched_injured": a_rapm["matched_injured_players"],
        "home_matched_injured": h_rapm["matched_injured_players"],
    }
    return (
        {
            "schema_version": CROSS_SEASON_ROW_SCHEMA,
            "data_fidelity": CROSS_SEASON_FIDELITY,
            "row_role": "prior_season_train",
            "season": g["season"],
            "date_iso": g["date_iso"],
            "poly_slug": f"nba-{away.lower()}-{home.lower()}-{g['date_iso']}",
            "away_team": away,
            "home_team": home,
            "winner_team": g["winner_team"],
            "final_away_score": int(g["final_away_score"]),
            "final_home_score": int(g["final_home_score"]),
            "tipoff_utc_s": tipoff_ts,
            "settled_utc_ms": (tipoff_ts + 14400) * 1000,
            "injury_pdf_pretip": {
                "pdf_date_iso": pretip_pdf["pdf_date_iso"],
                "pdf_slot": pretip_pdf["pdf_slot"],
                "published_utc_s": pretip_pdf["published_utc_s"],
                "lead_secs_before_tipoff": pretip_pdf["lead_secs_before_tipoff"],
                "not_yet_submitted_away": False,
                "not_yet_submitted_home": False,
                "listed_rows": len(pretip_pdf["rows"]),
            },
            "cross_season_features": feats,
        },
        None,
    )


def _enrich_eval_game_cross_season(
    task: dict[str, Any],
    *,
    injury_cache: CrossSeasonInjuryReportCache,
    fetch_fn: Any,
) -> tuple[dict[str, Any] | None, str | None]:
    g = task["game"]
    date_iso = g["date_iso"]
    away = g["away_team"]
    home = g["home_team"]
    tipoff_ts = int(g["tipoff_utc_s"])
    poly_slug = f"nba-{away.lower()}-{home.lower()}-{date_iso}"
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away, home)
    away_ticker = f"{event_ticker}-{away}"
    home_ticker = f"{event_ticker}-{home}"

    # 1. Dual-ticker Kalshi settlement verification
    try:
        ke = _fetch_json_kalshi_polite(
            f"https://api.elections.kalshi.com/trade-api/v2/events/{event_ticker}",
            fetch_fn=fetch_fn,
        )
    except Exception:
        return None, "kalshi_event_error"
    mkts = ke.get("markets") or []
    away_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == away_ticker), None)
    home_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == home_ticker), None)
    if not away_mkt or not home_mkt:
        return None, "missing_kalshi_markets"
    if away_mkt.get("status") != "finalized" or home_mkt.get("status") != "finalized":
        return None, "kalshi_not_finalized"
    away_res = str(away_mkt.get("result", "")).lower()
    home_res = str(home_mkt.get("result", "")).lower()
    if {away_res, home_res} != {"yes", "no"}:
        return None, "kalshi_ambiguous_result"
    if (away if away_res == "yes" else home) != g["winner_team"]:
        return None, "winner_mismatch"
    settled_utc_ms = _parse_iso_to_utc_ms(away_mkt.get("settlement_ts"))
    if settled_utc_ms is None:
        return None, "missing_settlement_ts"

    # 2. Kalshi 1m candlesticks T-6h..T-3m with freshness bounds
    url = (
        f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
        f"markets/{away_ticker}/candlesticks?"
        + urllib.parse.urlencode(
            {"start_ts": str(tipoff_ts - 6 * 3600), "end_ts": str(tipoff_ts - 180), "period_interval": "1"}
        )
    )
    try:
        kc_raw = _fetch_json_kalshi_polite(url, fetch_fn=fetch_fn)
    except Exception:
        return None, "kalshi_candles_error"
    raw_candles = (kc_raw.get("candlesticks") if isinstance(kc_raw, dict) else []) or []
    quote_pts = [q for c in raw_candles if (q := _parse_kalshi_candle_quotes(c)) is not None]
    quote_pts.sort(key=lambda q: q[0])

    t3m_quotes = [q for q in quote_pts if (tipoff_ts - 1800) <= q[0] <= (tipoff_ts - 180)]
    if not t3m_quotes:
        return None, "missing_or_stale_t3m_quote"
    t3m_ts, t3m_bid, t3m_ask, t3m_mid = t3m_quotes[-1]

    t1h_quotes = [q for q in quote_pts if (tipoff_ts - 5400) <= q[0] <= (tipoff_ts - 3600)]
    t1h_obj = (
        {
            "candle_end_ts": t1h_quotes[-1][0],
            "away_bid": t1h_quotes[-1][1],
            "away_ask": t1h_quotes[-1][2],
            "away_mid": t1h_quotes[-1][3],
        }
        if t1h_quotes
        else None
    )

    # 3. Strict-PIT & causal official NBA Injury PDFs (fail-closed)
    pretip_pdf = injury_cache.find_latest_strict_pit_report(
        tipoff_utc_s=tipoff_ts,
        away_team=away,
        home_team=home,
        min_lead_secs=max(900, tipoff_ts - t3m_ts),
    )
    if pretip_pdf is None or int(pretip_pdf["published_utc_s"]) > t3m_ts:
        return None, "missing_or_noncausal_pit_injury_pdf"

    t1h_pdf = (
        injury_cache.find_latest_strict_pit_report(
            tipoff_utc_s=tipoff_ts,
            away_team=away,
            home_team=home,
            min_lead_secs=max(3900, tipoff_ts - int(t1h_obj["candle_end_ts"])),
        )
        if t1h_obj is not None
        else None
    )
    if t1h_pdf is not None and t1h_obj is not None and int(t1h_pdf["published_utc_s"]) > int(t1h_obj["candle_end_ts"]):
        t1h_pdf = None

    # Cross-season RAPM + injury features at T-3m
    a_rapm = _score_team_rapm_injury_snapshot(
        away, task["away_team_mins"], task["global_rapm"], task["global_box"], task["away_recent"], pretip_pdf["rows"]
    )
    h_rapm = _score_team_rapm_injury_snapshot(
        home, task["home_team_mins"], task["global_rapm"], task["global_box"], task["home_recent"], pretip_pdf["rows"]
    )
    cross_feats = {
        **task["cross_team_feats"],
        "available_roster_rapm_diff": round(
            a_rapm["available_roster_rapm_pts"] - h_rapm["available_roster_rapm_pts"], 4
        ),
        "net_missing_rapm_diff": round(
            h_rapm["total_missing_rapm_pts"] - a_rapm["total_missing_rapm_pts"], 4
        ),
        "net_newly_missing_rapm_diff": round(
            h_rapm["newly_missing_rapm_pts"] - a_rapm["newly_missing_rapm_pts"], 4
        ),
        "net_returning_rapm_diff": round(
            a_rapm["returning_rapm_pts"] - h_rapm["returning_rapm_pts"], 4
        ),
        "away_matched_injured": a_rapm["matched_injured_players"],
        "home_matched_injured": h_rapm["matched_injured_players"],
    }

    # Strictly-PIT T-1h cross-season features
    cross_feats_t1h = None
    if t1h_pdf is not None:
        a_1h = _score_team_rapm_injury_snapshot(
            away, task["away_team_mins"], task["global_rapm"], task["global_box"], task["away_recent"], t1h_pdf["rows"]
        )
        h_1h = _score_team_rapm_injury_snapshot(
            home, task["home_team_mins"], task["global_rapm"], task["global_box"], task["home_recent"], t1h_pdf["rows"]
        )
        cross_feats_t1h = {
            **task["cross_team_feats"],
            "available_roster_rapm_diff": round(
                a_1h["available_roster_rapm_pts"] - h_1h["available_roster_rapm_pts"], 4
            ),
            "net_missing_rapm_diff": round(
                h_1h["total_missing_rapm_pts"] - a_1h["total_missing_rapm_pts"], 4
            ),
            "net_newly_missing_rapm_diff": round(
                h_1h["newly_missing_rapm_pts"] - a_1h["newly_missing_rapm_pts"], 4
            ),
            "net_returning_rapm_diff": round(
                a_1h["returning_rapm_pts"] - h_1h["returning_rapm_pts"], 4
            ),
        }

    # Single-season 2026-27-only control features (exact apples-to-apples benchmark)
    a_ss = _score_team_injury_snapshot(away, task["ss_away_players"], task["ss_away_recent"], pretip_pdf["rows"])
    h_ss = _score_team_injury_snapshot(home, task["ss_home_players"], task["ss_home_recent"], pretip_pdf["rows"])
    single_feats = {
        **task["ss_team_feats"],
        "available_roster_impact_diff": round(
            a_ss["available_roster_impact"] - h_ss["available_roster_impact"], 4
        ),
        "net_missing_impact_diff": round(
            h_ss["total_missing_impact"] - a_ss["total_missing_impact"], 4
        ),
        "net_newly_missing_diff": round(
            h_ss["newly_missing_impact"] - a_ss["newly_missing_impact"], 4
        ),
        "net_returning_diff": round(
            a_ss["returning_impact"] - h_ss["returning_impact"], 4
        ),
    }

    return (
        {
            "schema_version": CROSS_SEASON_ROW_SCHEMA,
            "data_fidelity": CROSS_SEASON_FIDELITY,
            "row_role": "oos_eval",
            "season": g["season"],
            "date_iso": date_iso,
            "poly_slug": poly_slug,
            "kalshi_event_ticker": event_ticker,
            "away_team": away,
            "home_team": home,
            "winner_team": g["winner_team"],
            "final_away_score": int(g["final_away_score"]),
            "final_home_score": int(g["final_home_score"]),
            "tipoff_utc_s": tipoff_ts,
            "settled_utc_ms": settled_utc_ms,
            "kalshi_t3m": {
                "candle_end_ts": t3m_ts,
                "away_bid": t3m_bid,
                "away_ask": t3m_ask,
                "away_mid": t3m_mid,
            },
            "kalshi_t1h": t1h_obj,
            "injury_pdf_pretip": {
                "pdf_date_iso": pretip_pdf["pdf_date_iso"],
                "pdf_slot": pretip_pdf["pdf_slot"],
                "published_utc_s": pretip_pdf["published_utc_s"],
                "lead_secs_before_tipoff": pretip_pdf["lead_secs_before_tipoff"],
                "not_yet_submitted_away": False,
                "not_yet_submitted_home": False,
                "listed_rows": len(pretip_pdf["rows"]),
            },
            "injury_pdf_t1h": (
                {
                    "pdf_date_iso": t1h_pdf["pdf_date_iso"],
                    "pdf_slot": t1h_pdf["pdf_slot"],
                    "published_utc_s": t1h_pdf["published_utc_s"],
                    "lead_secs_before_tipoff": t1h_pdf["lead_secs_before_tipoff"],
                }
                if t1h_pdf is not None
                else None
            ),
            "cross_season_features": cross_feats,
            "cross_season_features_t1h": cross_feats_t1h,
            "single_season_features": single_feats,
        },
        None,
    )


def fetch_cross_season_rapm_dataset(
    prior_season_start: str,
    prior_season_end: str,
    prior_train_start: str,
    cur_season_start: str,
    eval_start_date: str,
    end_date: str,
    out_path: Path,
    *,
    max_workers: int = 8,
    pdf_cache_dir: Path | None = None,
    fetch_fn: Any = fetch_json_https,
    fetch_pdf_fn: Any = _fetch_pdf_bytes_https,
) -> dict[str, Any]:
    """Fetch full 2025-26 prior season + 2026-27 current season ESPN boxscores, Injury PDFs, and Kalshi quotes."""
    prior_games = _fetch_season_scoreboard_games(
        prior_season_start, prior_season_end, season_label="2025-26", fetch_fn=fetch_fn
    )
    cur_games = _fetch_season_scoreboard_games(
        cur_season_start, end_date, season_label="2026-27", fetch_fn=fetch_fn
    )
    all_games = prior_games + cur_games

    # Fetch all ESPN boxscores in parallel
    boxscores_by_ev: dict[str, dict[str, list[dict[str, Any]]]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [pool.submit(_fetch_espn_boxscore_for_game, g, fetch_fn=fetch_fn) for g in all_games]
        for fut in concurrent.futures.as_completed(futs):
            ev_id, bmap = fut.result()
            if bmap:
                boxscores_by_ev[ev_id] = bmap

    # Track Cross-Season state strictly day-by-day across 2025-26 -> offseason carryover -> 2026-27
    cross_elos: dict[str, float] = defaultdict(lambda: ELO_BASE)
    season_margins: dict[str, list[int]] = defaultdict(list)
    last10_margins: dict[str, deque[int]] = defaultdict(lambda: deque(maxlen=10))
    played_dates: dict[str, list[dt.date]] = defaultdict(list)
    prior_season_final_margin: dict[str, float] = defaultdict(float)

    global_box_stats: dict[str, dict[str, Any]] = {}
    team_roster_mins: dict[str, dict[str, dict[str, Any]]] = defaultdict(dict)
    player_current_team: dict[str, str] = {}
    recent_team_rosters: dict[str, deque[set[str]]] = defaultdict(lambda: deque(maxlen=5))
    prior_stints: list[dict[str, Any]] = []
    cur_stints: list[dict[str, Any]] = []
    prior_rapm_center: dict[str, float] | None = None

    # Parallel single-season 2026-27 control state (reset at start of 2026-27)
    ss_elos: dict[str, float] = defaultdict(lambda: ELO_BASE)
    ss_season_margins: dict[str, list[int]] = defaultdict(list)
    ss_last10_margins: dict[str, deque[int]] = defaultdict(lambda: deque(maxlen=10))
    ss_played_dates: dict[str, list[dt.date]] = defaultdict(list)
    ss_team_players: dict[str, dict[str, dict[str, Any]]] = defaultdict(dict)
    ss_recent_rosters: dict[str, deque[set[str]]] = defaultdict(lambda: deque(maxlen=5))

    def _rest_stats(dates_list: list[dt.date], cur_date: dt.date) -> tuple[int, int, int]:
        if not dates_list:
            return 3, 0, 0
        delta_days = (cur_date - dates_list[-1]).days
        rest = max(1, min(delta_days, 5))
        is_b2b = 1 if delta_days == 1 else 0
        games_4d = sum(1 for d in dates_list if 1 <= (cur_date - d).days <= 3)
        return rest, is_b2b, games_4d

    def _team_feats(
        g: dict[str, Any],
        cur_date: dt.date,
        elos_map: dict[str, float],
        sm_map: dict[str, list[int]],
        l10_map: dict[str, deque[int]],
        pd_map: dict[str, list[dt.date]],
        *,
        prior_margin_map: dict[str, float] | None = None,
    ) -> dict[str, Any]:
        away, home = g["away_team"], g["home_team"]
        a_elo, h_elo = elos_map[away], elos_map[home]
        a_gp, h_gp = len(sm_map[away]), len(sm_map[home])
        a_sm = sum(sm_map[away]) / a_gp if a_gp > 0 else 0.0
        h_sm = sum(sm_map[home]) / h_gp if h_gp > 0 else 0.0
        if prior_margin_map is not None:
            # Empirical-Bayes blend of current season margin with 2025-26 prior net margin (shrinks early-season noise)
            a_sm = (a_gp * a_sm + 15.0 * 0.65 * prior_margin_map[away]) / (a_gp + 15.0)
            h_sm = (h_gp * h_sm + 15.0 * 0.65 * prior_margin_map[home]) / (h_gp + 15.0)
        a_l10 = sum(l10_map[away]) / len(l10_map[away]) if l10_map[away] else a_sm
        h_l10 = sum(l10_map[home]) / len(l10_map[home]) if l10_map[home] else h_sm
        a_rest, a_b2b, a_4d = _rest_stats(pd_map[away], cur_date)
        h_rest, h_b2b, h_4d = _rest_stats(pd_map[home], cur_date)
        elo_p = _elo_win_prob(a_elo, h_elo)
        return {
            "elo_diff": round(a_elo - h_elo, 3),
            "elo_away_prob": round(elo_p, 6),
            "zero_fit_away_prob": round(_sigmoid(_logit(elo_p) - B2B_LOGIT_PENALTY * float(a_b2b - h_b2b)), 6),
            "season_margin_diff": round(a_sm - h_sm, 4),
            "last10_margin_diff": round(a_l10 - h_l10, 4),
            "rest_days_diff": a_rest - h_rest,
            "b2b_diff": a_b2b - h_b2b,
            "fatigue_4d_diff": a_4d - h_4d,
        }

    # --- Phase A: Walk 2025-26 season day-by-day (strictly PIT) ---
    prior_by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in prior_games:
        prior_by_date[g["date_iso"]].append(g)

    prior_train_tasks: list[dict[str, Any]] = []
    cached_rapm: dict[str, float] = {}
    days_since_rapm_fit = 999

    for d in sorted(prior_by_date):
        cur_date = dt.date.fromisoformat(d)
        day_games = sorted(prior_by_date[d], key=lambda g: (int(g["tipoff_utc_s"]), str(g["ev_id"])))
        if d >= prior_train_start and days_since_rapm_fit >= 7:
            cached_rapm, _ = fit_boxscore_prior_ridge_rapm(prior_stints, global_box_stats)
            days_since_rapm_fit = 0
        days_since_rapm_fit += 1

        if d >= prior_train_start:
            rapm_snap = dict(cached_rapm)
            box_snap = {k: dict(v) for k, v in global_box_stats.items()}
            for g in day_games:
                away, home = g["away_team"], g["home_team"]
                prior_train_tasks.append(
                    {
                        "game": g,
                        "cross_team_feats": _team_feats(
                            g, cur_date, cross_elos, season_margins, last10_margins, played_dates
                        ),
                        "global_rapm": rapm_snap,
                        "global_box": box_snap,
                        "away_team_mins": {k: dict(v) for k, v in team_roster_mins[away].items()},
                        "home_team_mins": {k: dict(v) for k, v in team_roster_mins[home].items()},
                        "away_recent": deque(set(s) for s in recent_team_rosters[away]),
                        "home_recent": deque(set(s) for s in recent_team_rosters[home]),
                    }
                )

        # Apply today's completed 2025-26 outcomes & boxscores AFTER snapshotting
        for g in day_games:
            away, home = g["away_team"], g["home_team"]
            a_sc, h_sc = int(g["final_away_score"]), int(g["final_home_score"])
            cross_elos[away], cross_elos[home] = _update_mov_elo(
                cross_elos[away], cross_elos[home], away_score=a_sc, home_score=h_sc
            )
            season_margins[away].append(a_sc - h_sc)
            season_margins[home].append(h_sc - a_sc)
            last10_margins[away].append(a_sc - h_sc)
            last10_margins[home].append(h_sc - a_sc)
            played_dates[away].append(cur_date)
            played_dates[home].append(cur_date)

            bmap = boxscores_by_ev.get(str(g["ev_id"]))
            if not bmap:
                continue
            st = _build_stint_entry(g, bmap, weight=RAPM_PRIOR_GAME_WEIGHT)
            if st is not None:
                prior_stints.append(st)
            for team_abbr in (away, home):
                played_10m: set[str] = set()
                for p in bmap.get(team_abbr) or []:
                    pnorm = p["player_norm"]
                    m_val = float(p["minutes"])
                    grec = global_box_stats.get(pnorm)
                    if grec is None:
                        grec = {"eff_gp": 0.0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0, "cur_season_min": 0.0}
                        global_box_stats[pnorm] = grec
                    grec["eff_gp"] += 1.0
                    grec["total_min"] += m_val
                    grec["total_gmsc"] += float(p["gmsc"])
                    grec["total_pm"] += float(p["plus_minus"])
                    prev_team = player_current_team.get(pnorm)
                    if prev_team is not None and prev_team != team_abbr:
                        team_roster_mins[prev_team].pop(pnorm, None)
                    player_current_team[pnorm] = team_abbr
                    trec = team_roster_mins[team_abbr].get(pnorm)
                    if trec is None:
                        trec = {"gp": 0, "total_min": 0.0}
                        team_roster_mins[team_abbr][pnorm] = trec
                    trec["gp"] += 1
                    trec["total_min"] += m_val
                    if m_val >= 10.0:
                        played_10m.add(pnorm)
                if played_10m:
                    recent_team_rosters[team_abbr].append(played_10m)

    # --- Phase B: Offseason Carryover (2025-26 -> 2026-27) ---
    # 1. Fit full-season 2025-26 Ridge RAPM & apply offseason retention (0.75)
    rapm_2025_26_full, _ = fit_boxscore_prior_ridge_rapm(prior_stints, global_box_stats)
    prior_rapm_center = {
        p: round(RAPM_OFFSEASON_RETENTION * val, 4) for p, val in rapm_2025_26_full.items()
    }
    # 2. FiveThirtyEight 25% Elo mean-reversion toward 1500 & save 2025-26 final team net margins
    for team_abbr in list(cross_elos.keys()):
        cross_elos[team_abbr] = ELO_OFFSEASON_RETENTION * cross_elos[team_abbr] + (
            1.0 - ELO_OFFSEASON_RETENTION
        ) * ELO_BASE
        sm = season_margins[team_abbr]
        prior_season_final_margin[team_abbr] = (sum(sm) / len(sm)) if sm else 0.0
    season_margins.clear()
    last10_margins.clear()
    played_dates.clear()
    team_roster_mins.clear()
    player_current_team.clear()
    recent_team_rosters.clear()
    # 3. Decay 2025-26 global boxscore stats so 2026-27 evidence progressively dominates
    for pnorm, grec in global_box_stats.items():
        if grec["total_min"] > 0.0:
            eff_min = min(BOXSCORE_PRIOR_MIN_CAP, grec["total_min"] * BOXSCORE_OFFSEASON_DECAY)
            ratio = eff_min / grec["total_min"]
            grec["eff_gp"] *= ratio
            grec["total_min"] = eff_min
            grec["total_gmsc"] *= ratio
            grec["total_pm"] *= ratio
        grec["cur_season_min"] = 0.0

    # --- Phase C: Walk 2026-27 season day-by-day (strictly PIT) ---
    cur_by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in cur_games:
        cur_by_date[g["date_iso"]].append(g)

    eval_tasks: list[dict[str, Any]] = []
    for d in sorted(cur_by_date):
        cur_date = dt.date.fromisoformat(d)
        day_games = sorted(cur_by_date[d], key=lambda g: (int(g["tipoff_utc_s"]), str(g["ev_id"])))

        if eval_start_date <= d <= end_date:
            # Refit strictly-PIT Cross-Season Ridge RAPM on [decayed 2025-26 + prior 2026-27 days]
            rapm_today, _ = fit_boxscore_prior_ridge_rapm(
                prior_stints + cur_stints,
                global_box_stats,
                prior_rapm_center=prior_rapm_center,
            )
            box_snap = {k: dict(v) for k, v in global_box_stats.items()}
            for g in day_games:
                away, home = g["away_team"], g["home_team"]
                eval_tasks.append(
                    {
                        "game": g,
                        "cross_team_feats": _team_feats(
                            g,
                            cur_date,
                            cross_elos,
                            season_margins,
                            last10_margins,
                            played_dates,
                            prior_margin_map=prior_season_final_margin,
                        ),
                        "ss_team_feats": _team_feats(
                            g, cur_date, ss_elos, ss_season_margins, ss_last10_margins, ss_played_dates
                        ),
                        "global_rapm": rapm_today,
                        "global_box": box_snap,
                        "away_team_mins": {k: dict(v) for k, v in team_roster_mins[away].items()},
                        "home_team_mins": {k: dict(v) for k, v in team_roster_mins[home].items()},
                        "away_recent": deque(set(s) for s in recent_team_rosters[away]),
                        "home_recent": deque(set(s) for s in recent_team_rosters[home]),
                        "ss_away_players": {k: dict(v) for k, v in ss_team_players[away].items()},
                        "ss_home_players": {k: dict(v) for k, v in ss_team_players[home].items()},
                        "ss_away_recent": deque(set(s) for s in ss_recent_rosters[away]),
                        "ss_home_recent": deque(set(s) for s in ss_recent_rosters[home]),
                    }
                )

        # Apply today's completed 2026-27 outcomes & boxscores AFTER snapshotting
        for g in day_games:
            away, home = g["away_team"], g["home_team"]
            a_sc, h_sc = int(g["final_away_score"]), int(g["final_home_score"])
            cross_elos[away], cross_elos[home] = _update_mov_elo(
                cross_elos[away], cross_elos[home], away_score=a_sc, home_score=h_sc
            )
            ss_elos[away], ss_elos[home] = _update_mov_elo(
                ss_elos[away], ss_elos[home], away_score=a_sc, home_score=h_sc
            )
            for sm_m, l10_m, pd_m in (
                (season_margins, last10_margins, played_dates),
                (ss_season_margins, ss_last10_margins, ss_played_dates),
            ):
                sm_m[away].append(a_sc - h_sc)
                sm_m[home].append(h_sc - a_sc)
                l10_m[away].append(a_sc - h_sc)
                l10_m[home].append(h_sc - a_sc)
                pd_m[away].append(cur_date)
                pd_m[home].append(cur_date)

            bmap = boxscores_by_ev.get(str(g["ev_id"]))
            if not bmap:
                continue
            st = _build_stint_entry(g, bmap, weight=1.0)
            if st is not None:
                cur_stints.append(st)
            for team_abbr in (away, home):
                played_10m: set[str] = set()
                for p in bmap.get(team_abbr) or []:
                    pnorm = p["player_norm"]
                    m_val = float(p["minutes"])
                    grec = global_box_stats.get(pnorm)
                    if grec is None:
                        grec = {"eff_gp": 0.0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0, "cur_season_min": 0.0}
                        global_box_stats[pnorm] = grec
                    grec["eff_gp"] += 1.0
                    grec["total_min"] += m_val
                    grec["total_gmsc"] += float(p["gmsc"])
                    grec["total_pm"] += float(p["plus_minus"])
                    grec["cur_season_min"] += m_val

                    prev_team = player_current_team.get(pnorm)
                    if prev_team is not None and prev_team != team_abbr:
                        team_roster_mins[prev_team].pop(pnorm, None)
                        ss_team_players[prev_team].pop(pnorm, None)
                    player_current_team[pnorm] = team_abbr

                    trec = team_roster_mins[team_abbr].get(pnorm)
                    if trec is None:
                        trec = {"gp": 0, "total_min": 0.0}
                        team_roster_mins[team_abbr][pnorm] = trec
                    trec["gp"] += 1
                    trec["total_min"] += m_val

                    srec = ss_team_players[team_abbr].get(pnorm)
                    if srec is None:
                        srec = {"gp": 0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0}
                        ss_team_players[team_abbr][pnorm] = srec
                    srec["gp"] += 1
                    srec["total_min"] += m_val
                    srec["total_gmsc"] += float(p["gmsc"])
                    srec["total_pm"] += float(p["plus_minus"])
                    if m_val >= 10.0:
                        played_10m.add(pnorm)
                if played_10m:
                    recent_team_rosters[team_abbr].append(played_10m)
                    ss_recent_rosters[team_abbr].append(set(played_10m))

    # --- Phase D: Enrich prior-season training rows & 2026-27 eval rows with Injury PDFs & Kalshi ---
    injury_cache = CrossSeasonInjuryReportCache(fetch_pdf_fn=fetch_pdf_fn, cache_dir=pdf_cache_dir)
    prior_rows: list[dict[str, Any]] = []
    prior_skips: Counter[str] = Counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [pool.submit(_enrich_prior_train_game, t, injury_cache=injury_cache) for t in prior_train_tasks]
        for fut in concurrent.futures.as_completed(futs):
            row, err = fut.result()
            if err is not None:
                prior_skips[err] += 1
            elif row is not None:
                prior_rows.append(row)

    eval_rows: list[dict[str, Any]] = []
    eval_skips: Counter[str] = Counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [
            pool.submit(_enrich_eval_game_cross_season, t, injury_cache=injury_cache, fetch_fn=fetch_fn)
            for t in eval_tasks
        ]
        for fut in concurrent.futures.as_completed(futs):
            row, err = fut.result()
            if err is not None:
                eval_skips[err] += 1
            elif row is not None:
                eval_rows.append(row)

    all_out_rows = sorted(
        prior_rows + eval_rows,
        key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]),
    )
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as fh:
        for r in all_out_rows:
            fh.write(json.dumps(r, sort_keys=True, separators=(",", ":")) + "\n")

    raw_bytes = out_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})
    top_2025_26_rapm = sorted(rapm_2025_26_full.items(), key=lambda kv: kv[1], reverse=True)[:10]
    return {
        "schema_version": "monday.nba_cross_season_rapm_fetch_manifest.v1",
        "data_fidelity": CROSS_SEASON_FIDELITY,
        "prior_season_range": [prior_season_start, prior_season_end],
        "eval_date_range": [eval_start_date, end_date],
        "prior_season_games_indexed": len(prior_games),
        "cur_season_games_indexed": len(cur_games),
        "boxscores_fetched": len(boxscores_by_ev),
        "prior_train_rows_written": len(prior_rows),
        "prior_train_skip_reasons": dict(prior_skips),
        "eval_rows_written": len(eval_rows),
        "eval_skip_reasons": dict(eval_skips),
        "top_10_2025_26_rapm_per48": [{"player": p, "rapm_per48": v} for p, v in top_2025_26_rapm],
        "dataset_path": str(out_path),
        "dataset_sha256": dataset_sha256,
    }


def run_cross_season_rapm_study(
    dataset_path: Path,
    *,
    min_single_season_train: int = 80,
    min_cross_season_train: int = 200,
    l2_lambda: float = 20.0,
) -> dict[str, Any]:
    """Evaluate 2025-26 Cross-Season Ridge RAPM + Injury PDF vs Single-Season Control & Kalshi."""
    raw_bytes = dataset_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})

    prior_rows: list[dict[str, Any]] = []
    eval_rows: list[dict[str, Any]] = []
    pit_violations = 0
    incomplete_injury_skipped = 0

    for line in raw_bytes.decode("utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        r = json.loads(s)
        if r.get("schema_version") != CROSS_SEASON_ROW_SCHEMA:
            raise ValueError(f"Unsupported schema_version: {r.get('schema_version')}")
        tip = int(r["tipoff_utc_s"])
        pdf_pre = r.get("injury_pdf_pretip") or {}
        pdf_pre_ts = int(pdf_pre.get("published_utc_s", tip))
        if pdf_pre_ts > tip - 180:
            pit_violations += 1
            continue
        if (
            bool(pdf_pre.get("not_yet_submitted_away"))
            or bool(pdf_pre.get("not_yet_submitted_home"))
            or int(pdf_pre.get("listed_rows", 0)) <= 0
        ):
            incomplete_injury_skipped += 1
            continue

        role = r.get("row_role")
        if role == "prior_season_train":
            prior_rows.append(r)
        elif role == "oos_eval":
            t3m = r.get("kalshi_t3m") or {}
            t3m_ts = int(t3m.get("candle_end_ts", tip))
            if t3m_ts > tip - 180 or t3m_ts < tip - 1800 or pdf_pre_ts > t3m_ts:
                pit_violations += 1
                continue
            t1h = r.get("kalshi_t1h")
            if isinstance(t1h, dict):
                t1h_ts = int(t1h.get("candle_end_ts", tip))
                if t1h_ts > tip - 3600 or t1h_ts < tip - 5400:
                    pit_violations += 1
                    continue
            pdf_1h = r.get("injury_pdf_t1h")
            if isinstance(pdf_1h, dict) and int(pdf_1h.get("published_utc_s", tip)) > tip - 3600:
                pit_violations += 1
                continue
            eval_rows.append(r)
        else:
            raise ValueError(f"Unsupported row_role: {role}")

    if not eval_rows:
        raise ValueError(f"No valid oos_eval rows in {dataset_path}")

    prior_rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    eval_rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))

    eval_dates = sorted({r["date_iso"] for r in eval_rows})
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in eval_rows:
        by_date[r["date_iso"]].append(r)

    elo_keys = ["elo_diff", "season_margin_diff", "last10_margin_diff", "rest_days_diff", "b2b_diff"]
    rapm_keys = [
        "elo_diff",
        "season_margin_diff",
        "last10_margin_diff",
        "rest_days_diff",
        "b2b_diff",
        "available_roster_rapm_diff",
        "net_missing_rapm_diff",
        "net_newly_missing_rapm_diff",
        "net_returning_rapm_diff",
    ]
    ss_player_keys = [
        "elo_diff",
        "season_margin_diff",
        "last10_margin_diff",
        "rest_days_diff",
        "b2b_diff",
        "available_roster_impact_diff",
        "net_missing_impact_diff",
        "net_newly_missing_diff",
        "net_returning_diff",
    ]

    # Full 2026-27 OOS evaluation (zero cold-start waste thanks to 2025-26 training pool!)
    full_oos_rows: list[dict[str, Any]] = []
    full_y: list[float] = []
    full_mkt_t3m: list[float] = []
    full_xs_elo: list[float] = []
    full_xs_rapm: list[float] = []

    full_t1h_rows: list[dict[str, Any]] = []
    full_t1h_y: list[float] = []
    full_t1h_mkt: list[float] = []
    full_t1h_xs_rapm: list[float] = []

    # Paired control slice (dates where single-season 2026-27 has >= min_single_season_train)
    paired_rows: list[dict[str, Any]] = []
    paired_y: list[float] = []
    paired_mkt_t3m: list[float] = []
    paired_ss_team: list[float] = []
    paired_ss_player: list[float] = []
    paired_xs_elo: list[float] = []
    paired_xs_rapm: list[float] = []
    paired_blend_mkt_xs: list[float] = []

    # Store out-of-sample cross-season RAPM logits on prior 2026-27 eval rows so the 1-param
    # market+model blend is fitted strictly on OOS cross-season predictions (zero in-sample optimism!)
    prior_cur_eval_with_xs_pred: list[tuple[dict[str, Any], float]] = []
    prior_cur_settled: list[dict[str, Any]] = []
    convergence_failures = 0

    for d in eval_dates:
        day_rows = by_date[d]
        # Bind training label cutoffs to the earliest ACTUAL quote candle_end_ts on this day
        # (never later than nominal T-3m / T-1h), preventing leakage into earlier quotes.
        t3m_cutoff_ms = (
            min(
                min(int(r["tipoff_utc_s"]) - 180, int(r["kalshi_t3m"]["candle_end_ts"]))
                for r in day_rows
            )
            * 1000
        )
        t1h_cutoff_ms = (
            min(
                min(int(r["tipoff_utc_s"]) - 3600, int(r["kalshi_t1h"]["candle_end_ts"]))
                if isinstance(r.get("kalshi_t1h"), dict)
                else (int(r["tipoff_utc_s"]) - 3600)
                for r in day_rows
            )
            * 1000
        )

        xs_pool_t3m = [
            r for r in (prior_rows + prior_cur_settled) if int(r["settled_utc_ms"]) <= t3m_cutoff_ms
        ]
        xs_pool_t1h = [
            r for r in (prior_rows + prior_cur_settled) if int(r["settled_utc_ms"]) <= t1h_cutoff_ms
        ]
        ss_pool_t3m = [
            r for r in prior_cur_settled if int(r["settled_utc_ms"]) <= t3m_cutoff_ms
        ]

        day_xs_rapm_preds: dict[str, float] = {}
        day_xs_elo_preds: dict[str, float] = {}

        if len(xs_pool_t3m) >= min_cross_season_train:
            y_xs = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in xs_pool_t3m]
            z_xs = [0.0] * len(xs_pool_t3m)

            m_xe, s_xe = _standardize_fit(xs_pool_t3m, elo_keys, feature_field="cross_season_features")
            x_xe = [_vectorize(r, elo_keys, m_xe, s_xe, feature_field="cross_season_features") for r in xs_pool_t3m]
            w_xe, ok_xe = _fit_l2_logistic_residual(x_xe, z_xs, y_xs, l2_lambda=l2_lambda)

            m_xr, s_xr = _standardize_fit(xs_pool_t3m, rapm_keys, feature_field="cross_season_features")
            x_xr = [_vectorize(r, rapm_keys, m_xr, s_xr, feature_field="cross_season_features") for r in xs_pool_t3m]
            w_xr, ok_xr = _fit_l2_logistic_residual(x_xr, z_xs, y_xs, l2_lambda=l2_lambda)

            if not (ok_xe and ok_xr):
                convergence_failures += 1
            else:
                for r in day_rows:
                    y = 1.0 if r["winner_team"] == r["away_team"] else 0.0
                    p_mkt = float(r["kalshi_t3m"]["away_mid"])
                    p_xe = _sigmoid(
                        sum(w * x for w, x in zip(w_xe, _vectorize(r, elo_keys, m_xe, s_xe, feature_field="cross_season_features")))
                    )
                    p_xr = _sigmoid(
                        sum(w * x for w, x in zip(w_xr, _vectorize(r, rapm_keys, m_xr, s_xr, feature_field="cross_season_features")))
                    )
                    day_xs_elo_preds[r["poly_slug"]] = p_xe
                    day_xs_rapm_preds[r["poly_slug"]] = p_xr
                    full_oos_rows.append(r)
                    full_y.append(y)
                    full_mkt_t3m.append(p_mkt)
                    full_xs_elo.append(p_xe)
                    full_xs_rapm.append(p_xr)

        # Strictly-PIT T-1h cross-season RAPM evaluation
        if len(xs_pool_t1h) >= min_cross_season_train:
            y_1h = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in xs_pool_t1h]
            m_1h, s_1h = _standardize_fit(xs_pool_t1h, rapm_keys, feature_field="cross_season_features")
            x_1h = [_vectorize(r, rapm_keys, m_1h, s_1h, feature_field="cross_season_features") for r in xs_pool_t1h]
            w_1h, ok_1h = _fit_l2_logistic_residual(x_1h, [0.0] * len(xs_pool_t1h), y_1h, l2_lambda=l2_lambda)
            if ok_1h:
                for r in day_rows:
                    if (
                        isinstance(r.get("kalshi_t1h"), dict)
                        and isinstance(r.get("cross_season_features_t1h"), dict)
                        and isinstance(r.get("injury_pdf_t1h"), dict)
                        and int(r["injury_pdf_t1h"]["published_utc_s"])
                        <= int(r["kalshi_t1h"]["candle_end_ts"])
                    ):
                        p_1h = _sigmoid(
                            sum(
                                w * x
                                for w, x in zip(
                                    w_1h,
                                    _vectorize(r, rapm_keys, m_1h, s_1h, feature_field="cross_season_features_t1h"),
                                )
                            )
                        )
                        full_t1h_rows.append(r)
                        full_t1h_y.append(1.0 if r["winner_team"] == r["away_team"] else 0.0)
                        full_t1h_mkt.append(float(r["kalshi_t1h"]["away_mid"]))
                        full_t1h_xs_rapm.append(p_1h)

        # Paired control comparison once single-season 2026-27 has >= min_single_season_train
        if len(ss_pool_t3m) >= min_single_season_train and day_xs_rapm_preds:
            y_ss = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in ss_pool_t3m]
            z_ss = [0.0] * len(ss_pool_t3m)

            m_st, s_st = _standardize_fit(ss_pool_t3m, elo_keys, feature_field="single_season_features")
            x_st = [_vectorize(r, elo_keys, m_st, s_st, feature_field="single_season_features") for r in ss_pool_t3m]
            w_st, ok_st = _fit_l2_logistic_residual(x_st, z_ss, y_ss, l2_lambda=15.0)

            m_sp, s_sp = _standardize_fit(ss_pool_t3m, ss_player_keys, feature_field="single_season_features")
            x_sp = [_vectorize(r, ss_player_keys, m_sp, s_sp, feature_field="single_season_features") for r in ss_pool_t3m]
            w_sp, ok_sp = _fit_l2_logistic_residual(x_sp, z_ss, y_ss, l2_lambda=15.0)

            # Fit 1-parameter shrinkage blend: logit(p_blend) = logit(p_mkt) + b0 + b1 * (logit(p_xs_rapm) - logit(p_mkt))
            blend_pool = [
                (r, p_xs) for (r, p_xs) in prior_cur_eval_with_xs_pred if int(r["settled_utc_ms"]) <= t3m_cutoff_ms
            ]
            w_blend: list[float] | None = None
            if len(blend_pool) >= min_single_season_train:
                x_bl = [[1.0, _logit(p_xs) - _logit(float(r["kalshi_t3m"]["away_mid"]))] for (r, p_xs) in blend_pool]
                off_bl = [_logit(float(r["kalshi_t3m"]["away_mid"])) for (r, _) in blend_pool]
                y_bl = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for (r, _) in blend_pool]
                w_cand, ok_bl = _fit_l2_logistic_residual(x_bl, off_bl, y_bl, l2_lambda=25.0)
                if ok_bl:
                    w_blend = w_cand

            if ok_st and ok_sp:
                for r in day_rows:
                    slug = r["poly_slug"]
                    if slug not in day_xs_rapm_preds:
                        continue
                    y = 1.0 if r["winner_team"] == r["away_team"] else 0.0
                    p_mkt = float(r["kalshi_t3m"]["away_mid"])
                    p_st = _sigmoid(
                        sum(w * x for w, x in zip(w_st, _vectorize(r, elo_keys, m_st, s_st, feature_field="single_season_features")))
                    )
                    p_sp = _sigmoid(
                        sum(w * x for w, x in zip(w_sp, _vectorize(r, ss_player_keys, m_sp, s_sp, feature_field="single_season_features")))
                    )
                    p_xr = day_xs_rapm_preds[slug]
                    if w_blend is not None:
                        p_bl = _sigmoid(
                            _logit(p_mkt) + w_blend[0] + w_blend[1] * (_logit(p_xr) - _logit(p_mkt))
                        )
                    else:
                        p_bl = p_mkt
                    paired_rows.append(r)
                    paired_y.append(y)
                    paired_mkt_t3m.append(p_mkt)
                    paired_ss_team.append(p_st)
                    paired_ss_player.append(p_sp)
                    paired_xs_elo.append(day_xs_elo_preds[slug])
                    paired_xs_rapm.append(p_xr)
                    paired_blend_mkt_xs.append(p_bl)

        for r in day_rows:
            if r["poly_slug"] in day_xs_rapm_preds:
                prior_cur_eval_with_xs_pred.append((r, day_xs_rapm_preds[r["poly_slug"]]))
        prior_cur_settled.extend(day_rows)

    # Diagnostic full-fit weights on [prior + eval]
    diag_weights: dict[str, dict[str, float]] = {}
    all_fit = prior_rows + eval_rows
    if len(all_fit) >= min_cross_season_train:
        y_all = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in all_fit]
        m_all, s_all = _standardize_fit(all_fit, rapm_keys, feature_field="cross_season_features")
        x_all = [_vectorize(r, rapm_keys, m_all, s_all, feature_field="cross_season_features") for r in all_fit]
        w_all, ok_all = _fit_l2_logistic_residual(x_all, [0.0] * len(all_fit), y_all, l2_lambda=l2_lambda)
        if ok_all:
            diag_weights["cross_season_rapm_injury_full_fit"] = {
                k: round(w, 6) for k, w in zip(["intercept"] + rapm_keys, w_all)
            }

    full_bench = {
        "oos_games": len(full_oos_rows),
        "convergence_failures": convergence_failures,
        "kalshi_close_t3m": _score_forecast_series(full_mkt_t3m, full_mkt_t3m, full_y),
        "cross_season_elo_carryover_lr": _score_forecast_series(full_xs_elo, full_mkt_t3m, full_y),
        "cross_season_rapm_injury_lr": _score_forecast_series(full_xs_rapm, full_mkt_t3m, full_y),
        "t1h_oos_games": len(full_t1h_rows),
        "kalshi_t1h": _score_forecast_series(full_t1h_mkt, full_t1h_mkt, full_t1h_y),
        "cross_season_rapm_injury_vs_t1h": _score_forecast_series(full_t1h_xs_rapm, full_t1h_mkt, full_t1h_y),
    }

    paired_bench = {
        "oos_games": len(paired_rows),
        "kalshi_close_t3m": _score_forecast_series(paired_mkt_t3m, paired_mkt_t3m, paired_y),
        "single_season_team_only_control": _score_forecast_series(paired_ss_team, paired_mkt_t3m, paired_y),
        "single_season_player_injury_control": _score_forecast_series(paired_ss_player, paired_mkt_t3m, paired_y),
        "cross_season_elo_carryover_lr": _score_forecast_series(paired_xs_elo, paired_mkt_t3m, paired_y),
        "cross_season_rapm_injury_lr": _score_forecast_series(paired_xs_rapm, paired_mkt_t3m, paired_y),
        "kalshi_plus_cross_season_blend_lr": _score_forecast_series(paired_blend_mkt_xs, paired_mkt_t3m, paired_y),
    }
    ss_p_brier = paired_bench["single_season_player_injury_control"]["brier"]
    xs_r_brier = paired_bench["cross_season_rapm_injury_lr"]["brier"]
    paired_bench["cross_season_rapm_gain_vs_single_season_player"] = (
        round((ss_p_brier - xs_r_brier) / ss_p_brier, 6)
        if (ss_p_brier is not None and xs_r_brier is not None and ss_p_brier > 0.0)
        else None
    )

    taker_arms = {
        "xs_rapm_t3m_edge300_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(full_oos_rows, full_xs_rapm)),
            quote_key="kalshi_t3m",
            min_edge_bps=300.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
        "xs_rapm_t3m_edge300_kalshi": _evaluate_pregame_taker_arm(
            list(zip(full_oos_rows, full_xs_rapm)),
            quote_key="kalshi_t3m",
            min_edge_bps=300.0,
            fee_rate=KALSHI_TAKER_FEE_RATE,
        ),
        "xs_rapm_t1h_edge300_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(full_t1h_rows, full_t1h_xs_rapm)),
            quote_key="kalshi_t1h",
            min_edge_bps=300.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
        "kalshi_xs_blend_t3m_edge150_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(paired_rows, paired_blend_mkt_xs)),
            quote_key="kalshi_t3m",
            min_edge_bps=150.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
    }

    has_oos = len(full_oos_rows) > 0
    evaluation_status = "evaluated" if has_oos else "insufficient_oos_evidence"
    xs_beats_kalshi_close = has_oos and (
        (full_bench["cross_season_rapm_injury_lr"]["brier_skill_vs_market"] or -1.0) > 0.005
    )
    blend_beats_kalshi_close = len(paired_rows) > 0 and (
        (paired_bench["kalshi_plus_cross_season_blend_lr"]["brier_skill_vs_market"] or -1.0) > 0.002
    )
    xs_beats_kalshi_t1h = len(full_t1h_rows) > 0 and (
        (full_bench["cross_season_rapm_injury_vs_t1h"]["brier_skill_vs_market"] or -1.0) > 0.005
    )
    taker_passed = has_oos and any(
        int(arm["trades"]) >= 20
        and float(arm["binomial_z_vs_eff_cost"] or 0.0) >= 1.96
        and float(arm["net_return_bps"] or 0.0) > 0.0
        for arm in taker_arms.values()
    )
    falsified_verdict: bool | None = (
        not (xs_beats_kalshi_close or blend_beats_kalshi_close or xs_beats_kalshi_t1h or taker_passed)
        if has_oos
        else None
    )

    body = {
        "schema_version": CROSS_SEASON_REPORT_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "data_fidelity": CROSS_SEASON_FIDELITY,
        "evaluation_status": evaluation_status,
        "dataset_path": str(dataset_path),
        "dataset_sha256": dataset_sha256,
        "prior_train_games": len(prior_rows),
        "eval_date_range": [eval_dates[0], eval_dates[-1]],
        "eval_games": len(eval_rows),
        "total_games": len(eval_rows),
        "pit_violations": pit_violations,
        "incomplete_injury_rows_skipped": incomplete_injury_skipped,
        "full_oos_benchmark": full_bench,
        "paired_single_vs_cross_season_benchmark": paired_bench,
        "pregame_real_ask_taker_arms": taker_arms,
        "diagnostic_full_fit_weights": diag_weights,
        "cross_season_rapm_beats_kalshi_close": xs_beats_kalshi_close,
        "kalshi_plus_cross_season_blend_beats_close": blend_beats_kalshi_close,
        "cross_season_rapm_beats_kalshi_t1h": xs_beats_kalshi_t1h,
        "real_ask_taker_passed_oos": taker_passed,
        "falsified": falsified_verdict,
    }
    report_sha256 = sha256_jcs_value(body)
    return {**body, "report_sha256": report_sha256}


def export_cross_season_rapm_player_table(
    prior_season_start: str,
    prior_season_end: str,
    cur_season_start: str,
    as_of_date: str,
    out_path: Path | None = None,
    *,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Export an RFC-8785 JCS SHA-256-sealed Cross-Season Ridge RAPM player valuation table.

    Uses strictly completed ESPN boxscores from `prior_season_start..prior_season_end`
    (with 0.75 offseason RAPM retention) plus `cur_season_start..as_of_date` inclusive.
    Consumed read-only by the Rust sub-second breaking-injury Shadow repricer.
    """
    prior_games = _fetch_season_scoreboard_games(
        prior_season_start, prior_season_end, season_label="2025-26", fetch_fn=fetch_fn
    )
    cur_games = _fetch_season_scoreboard_games(
        cur_season_start, as_of_date, season_label="2026-27", fetch_fn=fetch_fn
    )
    all_games = prior_games + cur_games

    boxscores_by_ev: dict[str, dict[str, list[dict[str, Any]]]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [pool.submit(_fetch_espn_boxscore_for_game, g, fetch_fn=fetch_fn) for g in all_games]
        for fut in concurrent.futures.as_completed(futs):
            ev_id, bmap = fut.result()
            if bmap:
                boxscores_by_ev[ev_id] = bmap

    global_box_stats: dict[str, dict[str, Any]] = {}
    prior_stints: list[dict[str, Any]] = []
    cur_stints: list[dict[str, Any]] = []
    player_display_name: dict[str, str] = {}
    player_latest_team: dict[str, str] = {}
    cur_team_stats: dict[str, dict[str, Any]] = {}
    prior_team_stats: dict[str, dict[str, Any]] = {}

    for g in sorted(prior_games, key=lambda x: (str(x["date_iso"]), int(x["tipoff_utc_s"]), str(x["ev_id"]))):
        bmap = boxscores_by_ev.get(str(g["ev_id"]))
        if not bmap:
            continue
        st = _build_stint_entry(g, bmap, weight=RAPM_PRIOR_GAME_WEIGHT)
        if st is not None:
            prior_stints.append(st)
        for team_abbr in (g["away_team"], g["home_team"]):
            for p in bmap.get(team_abbr) or []:
                pnorm = p["player_norm"]
                m_val = float(p["minutes"])
                if p.get("player_raw"):
                    player_display_name[pnorm] = str(p["player_raw"])
                player_latest_team[pnorm] = team_abbr
                grec = global_box_stats.get(pnorm)
                if grec is None:
                    grec = {"eff_gp": 0.0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0, "cur_season_min": 0.0}
                    global_box_stats[pnorm] = grec
                grec["eff_gp"] += 1.0
                grec["total_min"] += m_val
                grec["total_gmsc"] += float(p["gmsc"])
                grec["total_pm"] += float(p["plus_minus"])

                prec = prior_team_stats.get(pnorm)
                if prec is None:
                    prec = {"gp": 0, "starts": 0, "total_min": 0.0}
                    prior_team_stats[pnorm] = prec
                prec["gp"] += 1
                if p.get("starter"):
                    prec["starts"] += 1
                prec["total_min"] += m_val

    rapm_prior_full, _ = fit_boxscore_prior_ridge_rapm(prior_stints, global_box_stats)
    prior_rapm_center = {
        p: round(RAPM_OFFSEASON_RETENTION * val, 4) for p, val in rapm_prior_full.items()
    }

    for grec in global_box_stats.values():
        if grec["total_min"] > 0.0:
            eff_min = min(BOXSCORE_PRIOR_MIN_CAP, grec["total_min"] * BOXSCORE_OFFSEASON_DECAY)
            ratio = eff_min / grec["total_min"]
            grec["eff_gp"] *= ratio
            grec["total_min"] = eff_min
            grec["total_gmsc"] *= ratio
            grec["total_pm"] *= ratio
        grec["cur_season_min"] = 0.0

    for g in sorted(cur_games, key=lambda x: (str(x["date_iso"]), int(x["tipoff_utc_s"]), str(x["ev_id"]))):
        bmap = boxscores_by_ev.get(str(g["ev_id"]))
        if not bmap:
            continue
        st = _build_stint_entry(g, bmap, weight=1.0)
        if st is not None:
            cur_stints.append(st)
        for team_abbr in (g["away_team"], g["home_team"]):
            for p in bmap.get(team_abbr) or []:
                pnorm = p["player_norm"]
                m_val = float(p["minutes"])
                if p.get("player_raw"):
                    player_display_name[pnorm] = str(p["player_raw"])
                prev_team = player_latest_team.get(pnorm)
                if prev_team is not None and prev_team != team_abbr:
                    # Reset current-team minute accumulator after mid-season trade
                    cur_team_stats.pop(pnorm, None)
                player_latest_team[pnorm] = team_abbr

                grec = global_box_stats.get(pnorm)
                if grec is None:
                    grec = {"eff_gp": 0.0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0, "cur_season_min": 0.0}
                    global_box_stats[pnorm] = grec
                grec["eff_gp"] += 1.0
                grec["total_min"] += m_val
                grec["total_gmsc"] += float(p["gmsc"])
                grec["total_pm"] += float(p["plus_minus"])
                grec["cur_season_min"] += m_val

                crec = cur_team_stats.get(pnorm)
                if crec is None:
                    crec = {"gp": 0, "starts": 0, "total_min": 0.0}
                    cur_team_stats[pnorm] = crec
                crec["gp"] += 1
                if p.get("starter"):
                    crec["starts"] += 1
                crec["total_min"] += m_val

    rapm_final, home_away_intercept = fit_boxscore_prior_ridge_rapm(
        prior_stints + cur_stints,
        global_box_stats,
        prior_rapm_center=prior_rapm_center,
    )

    players_out: list[dict[str, Any]] = []
    for pnorm in sorted(rapm_final.keys()):
        team_abbr = player_latest_team.get(pnorm, "")
        if not team_abbr:
            continue
        crec = cur_team_stats.get(pnorm)
        prec = prior_team_stats.get(pnorm)
        cur_gp = int(crec["gp"]) if crec else 0
        prior_min = float(prec["total_min"]) if prec else 0.0
        # Keep every active 2026-27 player plus injured/returning 2025-26 regulars (>= 200 prior min)
        if cur_gp == 0 and prior_min < 200.0:
            continue

        if crec and crec["gp"] > 0:
            gp = int(crec["gp"])
            exp_min = (float(crec["total_min"]) / gp) * (gp / (gp + MIN_SHRINK_GAMES))
            if prec and prec["gp"] > 0:
                prior_mpg = float(prec["total_min"]) / int(prec["gp"])
                w_cur = gp / (gp + 8.0)
                exp_min = w_cur * (float(crec["total_min"]) / gp) + (1.0 - w_cur) * prior_mpg
            starter_rate = float(crec["starts"]) / gp
        elif prec and prec["gp"] > 0:
            pgp = int(prec["gp"])
            exp_min = (float(prec["total_min"]) / pgp) * (pgp / (pgp + 4.0))
            starter_rate = float(prec["starts"]) / pgp
        else:
            continue

        if exp_min < 6.0:
            continue

        rapm48 = float(rapm_final[pnorm])
        vor_pts = max(0.0, rapm48 + 2.0) * (exp_min / 48.0)
        spread_impact_pts = vor_pts * RAPM_REPLACEMENT_DISCOUNT
        out_logit_shift = min(MAX_SINGLE_PLAYER_OUT_LOGIT, spread_impact_pts * NBA_LOGIT_PER_POINT)
        typical_starter = bool(
            exp_min >= 25.0 and starter_rate >= 0.55 and out_logit_shift >= 0.14
        )
        players_out.append(
            {
                "player_norm": pnorm,
                "display_name": player_display_name.get(pnorm, pnorm.title()),
                "team_abbr": team_abbr,
                "rapm_per48": round(rapm48, 4),
                "expected_min_per_game": round(exp_min, 2),
                "vor_pts_per_game": round(vor_pts, 4),
                "spread_impact_pts": round(spread_impact_pts, 4),
                "out_logit_shift": round(out_logit_shift, 4),
                "typical_starter": typical_starter,
                "cur_season_gp": cur_gp,
            }
        )

    body = {
        "schema_version": RAPM_PLAYER_TABLE_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "prior_season_range": [prior_season_start, prior_season_end],
        "cur_season_range": [cur_season_start, as_of_date],
        "as_of_date": as_of_date,
        "prior_games_used": len(prior_stints),
        "cur_games_used": len(cur_stints),
        "home_away_intercept_pts": round(home_away_intercept, 4),
        "rapm_replacement_discount": RAPM_REPLACEMENT_DISCOUNT,
        "nba_logit_per_point": NBA_LOGIT_PER_POINT,
        "player_count": len(players_out),
        "players": players_out,
    }
    artifact = {**body, "artifact_sha256": sha256_jcs_value(body)}

    if out_path is not None:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = out_path.with_suffix(out_path.suffix + ".tmp")
        tmp.write_text(json.dumps(artifact, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        tmp.replace(out_path)

    return artifact
