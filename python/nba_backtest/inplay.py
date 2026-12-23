"""Live in-play NBA dead-ball checkpoint extractor, Stern/Gabel-Redner win-probability model,
and strict-PIT historical backtest evaluator (`SHADOW_ONLY_ZERO_REAL_MONEY`).

Aligns ESPN Play-by-Play UTC wallclock stoppages (`halftime`, `quarter_break`, `timeout`)
with Polymarket Data API v2 1-minute `prices-history` and Kalshi `KXNBAGAME` 1-minute
candlesticks strictly inside verified dead-ball intervals:
  `checkpoint_wallclock_s + 60 <= bar_ts <= next_play_wallclock_s - 60`.

Explicitly stamped `INPLAY_1M_BARS_NO_L2_DEPTH`: 1-minute historical bars do not establish
L2 order-book depth, queue position, or sub-second court-siding cancellation latency.
"""

from __future__ import annotations

import concurrent.futures
import json
import math
import urllib.parse
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from .historical import (
    _extract_poly_moneyline_market,
    _fetch_kalshi_pre_tipoff_snapshot,
    _fetch_poly_pre_tipoff_price_snapshot,
    _iter_dates,
    _parse_iso_to_utc_s,
)
from .settlement import (
    fetch_json_https,
    parse_polymarket_gamma_resolution,
)
from .spec import (
    EXECUTION_MODE,
    NbaBacktestSpec,
    build_kalshi_nba_event_ticker,
    compute_fractional_kelly_usd,
    is_valid_prob,
    logit,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
    sigmoid,
)

INPLAY_DATA_FIDELITY = "INPLAY_1M_BARS_NO_L2_DEPTH"
REGULATION_SECONDS = 2880  # 4 x 12-minute NBA quarters
QUARTER_SECONDS = 720
DEAD_BALL_BUFFER_SECS = 60


@dataclass(frozen=True)
class InPlayModelSpec:
    execution_mode: str = EXECUTION_MODE
    # Modern 3PT-era NBA full-game score-margin std dev (~14.0 pts; 1994 Stern baseline was ~12.0).
    sigma_full_pts: float = 14.0
    restoring_kappa: float = 0.08
    w_kalshi_live_logit: float = 0.60
    w_stern_logit: float = 0.35
    l2_ridge_lambda: float = 1.0
    min_net_taker_edge_prob: float = 0.018
    min_stern_taker_edge_prob: float = 0.025
    min_run_fade_pts: int = 8
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS
    min_secs_remaining: int = 180  # Exclude InPlayLateClose final 3 minutes of Q4 and OT
    poly_taker_fee_rate: float = 0.05
    poly_taker_fee_exponent: float = 1.0
    reference_capital_usd: float = 5000.0
    max_per_game_usd: float = 150.0
    kelly_fraction: float = 0.25

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def sha256(self) -> str:
        return sha256_jcs_value(self.to_dict())

    def to_backtest_spec(self) -> NbaBacktestSpec:
        return NbaBacktestSpec(
            poly_taker_fee_rate=self.poly_taker_fee_rate,
            poly_taker_fee_exponent=self.poly_taker_fee_exponent,
            min_net_taker_edge_prob=self.min_net_taker_edge_prob,
            reference_capital_usd=self.reference_capital_usd,
            max_per_game_usd=self.max_per_game_usd,
            kelly_fraction=self.kelly_fraction,
        )


def _norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def _norm_ppf(p: float) -> float:
    """Acklam rational approximation to standard normal inverse CDF (error < 1.15e-9)."""
    p = min(max(p, 1e-6), 1.0 - 1e-6)
    a = (
        -3.969683028665376e01,
        2.209460984245205e02,
        -2.759285104469687e02,
        1.383577518672690e02,
        -3.066479806614716e01,
        2.506628277459239e00,
    )
    b = (
        -5.447609879822406e01,
        1.615858368580409e02,
        -1.556989798598866e02,
        6.680131188771972e01,
        -1.328068155288572e01,
    )
    c = (
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e00,
        -2.549732539343734e00,
        4.374664141464968e00,
        2.938163982698783e00,
    )
    d = (
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e00,
        3.754408661907416e00,
    )
    p_low = 0.02425
    p_high = 1.0 - p_low
    if p < p_low:
        q = math.sqrt(-2.0 * math.log(p))
        return (((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5]) / (
            (((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0
        )
    if p <= p_high:
        q = p - 0.5
        r = q * q
        return (
            (((((a[0] * r + a[1]) * r + a[2]) * r + a[3]) * r + a[4]) * r + a[5]) * q
        ) / (((((b[0] * r + b[1]) * r + b[2]) * r + b[3]) * r + b[4]) * r + 1.0)
    q = math.sqrt(-2.0 * math.log(1.0 - p))
    return -(((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5]) / (
        (((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0
    )


def compute_stern_gabel_redner_prob(
    pregame_away_prob: float,
    score_diff_away_minus_home: int,
    secs_remaining: int,
    *,
    spec: InPlayModelSpec | None = None,
) -> float:
    """Stern (1994) Brownian motion win probability with Gabel & Redner (2012) restoring force."""
    cfg = spec or InPlayModelSpec()
    if secs_remaining <= 0:
        if score_diff_away_minus_home > 0:
            return 0.9999
        if score_diff_away_minus_home < 0:
            return 0.0001
        return 0.5
    f = min(max(secs_remaining / float(REGULATION_SECONDS), 1e-4), 1.0)
    mu_full = cfg.sigma_full_pts * _norm_ppf(pregame_away_prob)
    expected_final_diff = (
        float(score_diff_away_minus_home) * (1.0 - cfg.restoring_kappa * f)
        + mu_full * f
    )
    sd_rem = cfg.sigma_full_pts * math.sqrt(f)
    return round(min(max(_norm_cdf(expected_final_diff / sd_rem), 1e-4), 1.0 - 1e-4), 6)


def _is_valid_model_prob(p: float | None) -> bool:
    return p is not None and math.isfinite(p) and 0.0 < p < 1.0


def compute_inplay_fair_prob_l2(
    poly_live_prob: float,
    *,
    kalshi_live_mid: float | None = None,
    stern_gr_prob: float | None = None,
    spec: InPlayModelSpec | None = None,
) -> float:
    """Logit-Offset L2 shrinkage around live Polymarket price using live Kalshi + Stern-GR."""
    cfg = spec or InPlayModelSpec()
    base_logit = logit(poly_live_prob)
    res_sum = 0.0
    weight_sum = 0.0
    if is_valid_prob(kalshi_live_mid):
        assert kalshi_live_mid is not None
        res_sum += cfg.w_kalshi_live_logit * (logit(kalshi_live_mid) - base_logit)
        weight_sum += cfg.w_kalshi_live_logit
    if _is_valid_model_prob(stern_gr_prob):
        assert stern_gr_prob is not None
        res_sum += cfg.w_stern_logit * (logit(stern_gr_prob) - base_logit)
        weight_sum += cfg.w_stern_logit
    shrunk = res_sum / (weight_sum + cfg.l2_ridge_lambda)
    return round(sigmoid(base_logit + shrunk), 6)


def parse_espn_clock_secs(display_value: str | None) -> int | None:
    if not display_value:
        return None
    s = display_value.strip()
    if ":" in s:
        parts = s.split(":")
        if len(parts) != 2:
            return None
        try:
            mins = int(parts[0])
            secs = float(parts[1])
            return max(0, int(round(mins * 60 + secs)))
        except ValueError:
            return None
    try:
        return max(0, int(round(float(s))))
    except ValueError:
        return None


def _parse_optional_score(val: Any) -> int | None:
    if val is None or isinstance(val, bool):
        return None
    try:
        parsed = int(val)
    except (TypeError, ValueError):
        return None
    return parsed if parsed >= 0 else None


def extract_dead_ball_checkpoints(
    plays: list[dict[str, Any]],
    *,
    min_secs_remaining: int = 180,
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS,
) -> list[dict[str, Any]]:
    """Extract verified dead-ball checkpoints (`halftime`, `quarter_break`, `timeout`) from ESPN plays.

    Preserves the full raw play sequence so timestamp or score gaps never get skipped across:
    - Any checkpoint with missing `wallclock`, `period`, `clock`, `awayScore`, or `homeScore`
      is rejected fail-closed (never fabricating `0` scores).
    - If a subsequent play advances the clock/score/period (or has unparseable clock/period)
      without a valid `wallclock`, the stoppage boundary is unverified and the checkpoint is rejected.
    - Guarantees `next_play_wallclock_s - checkpoint_wallclock_s >= 2 * dead_ball_buffer_secs`.
    """
    parsed_plays: list[dict[str, Any]] = []
    for raw in plays:
        wc = _parse_iso_to_utc_s(raw.get("wallclock"))
        period = (raw.get("period") or {}).get("number")
        valid_period = isinstance(period, int) and 1 <= period <= 4
        clock_secs = parse_espn_clock_secs((raw.get("clock") or {}).get("displayValue"))
        secs_rem = (
            (4 - period) * QUARTER_SECONDS + clock_secs
            if (valid_period and clock_secs is not None)
            else None
        )
        elapsed_game_s = (
            REGULATION_SECONDS - secs_rem if secs_rem is not None else None
        )
        away_sc = _parse_optional_score(raw.get("awayScore"))
        home_sc = _parse_optional_score(raw.get("homeScore"))
        type_text = str((raw.get("type") or {}).get("text", "")).strip()
        text = str(raw.get("text") or "").strip()
        is_scoring = bool(raw.get("scoringPlay", False))
        parsed_plays.append(
            {
                "wallclock_s": wc,
                "period": period if valid_period else None,
                "clock_secs": clock_secs,
                "secs_remaining": secs_rem,
                "elapsed_game_s": elapsed_game_s,
                "away_score": away_sc,
                "home_score": home_sc,
                "type_text": type_text,
                "text": text,
                "scoring_play": is_scoring,
            }
        )

    checkpoints: list[dict[str, Any]] = []
    min_stoppage_span = 2 * int(dead_ball_buffer_secs)

    for idx, pl in enumerate(parsed_plays):
        if (
            pl["wallclock_s"] is None
            or pl["period"] is None
            or pl["secs_remaining"] is None
            or pl["elapsed_game_s"] is None
            or pl["away_score"] is None
            or pl["home_score"] is None
        ):
            continue
        if pl["secs_remaining"] < min_secs_remaining:
            continue
        t_low = pl["type_text"].lower()
        regime: str | None = None
        if "end period" in t_low:
            if pl["period"] == 2:
                regime = "halftime"
            elif pl["period"] in (1, 3):
                regime = "quarter_break"
        elif "timeout" in t_low:
            regime = "timeout"
        if regime is None:
            continue

        # Scan raw subsequent plays without skipping timestamp/state gaps:
        # fail closed whenever play resumption occurs on an event lacking a valid `wallclock_s`.
        next_live_wc: int | None = None
        for nxt in parsed_plays[idx + 1 :]:
            state_changed_or_unknown = (
                nxt["secs_remaining"] is None
                or nxt["period"] is None
                or nxt["secs_remaining"] != pl["secs_remaining"]
                or nxt["period"] != pl["period"]
                or (nxt["away_score"] is not None and nxt["away_score"] != pl["away_score"])
                or (nxt["home_score"] is not None and nxt["home_score"] != pl["home_score"])
                or nxt["scoring_play"]
            )
            if not state_changed_or_unknown:
                continue
            if nxt["wallclock_s"] is None or nxt["wallclock_s"] <= pl["wallclock_s"]:
                # Resumption boundary has a missing or non-monotonic wallclock -> reject checkpoint!
                next_live_wc = None
                break
            next_live_wc = nxt["wallclock_s"]
            break
        if next_live_wc is None:
            continue
        stoppage_secs = next_live_wc - pl["wallclock_s"]
        if stoppage_secs < min_stoppage_span:
            continue

        # Compute net scoring run over the preceding 180 seconds of game clock using verified scores only.
        # Only default to (0, 0) when `target_prev_elapsed == 0` (opening 3 minutes of Q1);
        # otherwise require an observed prior play at or before `target_prev_elapsed` or leave `None`.
        target_prev_elapsed = max(0, pl["elapsed_game_s"] - 180)
        base_away: int | None = 0 if target_prev_elapsed == 0 else None
        base_home: int | None = 0 if target_prev_elapsed == 0 else None
        for prev in parsed_plays[: idx + 1]:
            if prev["elapsed_game_s"] is None:
                continue
            if prev["elapsed_game_s"] <= target_prev_elapsed:
                if prev["away_score"] is not None and prev["home_score"] is not None:
                    base_away = prev["away_score"]
                    base_home = prev["home_score"]
            else:
                break
        if base_away is not None and base_home is not None:
            run_away: int | None = pl["away_score"] - base_away
            run_home: int | None = pl["home_score"] - base_home
            run_net: int | None = run_away - run_home
        else:
            run_away = None
            run_home = None
            run_net = None

        checkpoints.append(
            {
                "regime": regime,
                "period": pl["period"],
                "secs_remaining": pl["secs_remaining"],
                "away_score": pl["away_score"],
                "home_score": pl["home_score"],
                "score_diff": pl["away_score"] - pl["home_score"],
                "run_last_3m_away": run_away,
                "run_last_3m_home": run_home,
                "run_last_3m_net": run_net,
                "checkpoint_wallclock_s": pl["wallclock_s"],
                "next_play_wallclock_s": next_live_wc,
                "stoppage_secs": stoppage_secs,
                "window_start_s": pl["wallclock_s"] + dead_ball_buffer_secs,
                "window_end_s": next_live_wc - dead_ball_buffer_secs,
            }
        )
    return checkpoints


def _process_single_inplay_game(
    item: dict[str, Any],
    *,
    tipoff_freeze_seconds: int,
    dead_ball_buffer_secs: int,
    min_secs_remaining: int,
    fetch_fn: Any,
) -> tuple[list[dict[str, Any]], dict[str, Any] | None]:
    date_iso = item["date_iso"]
    away_team = item["away_team"]
    home_team = item["home_team"]
    espn_winner = item["espn_winner"]
    tipoff_ts = item["tipoff_ts"]
    ev_id = item["ev_id"]
    poly_slug = f"nba-{away_team.lower()}-{home_team.lower()}-{date_iso}"

    try:
        gamma = fetch_fn(
            f"https://gamma-api.polymarket.com/events?slug={urllib.parse.quote(poly_slug)}"
        )
    except Exception as exc:
        return [], {"poly_slug": poly_slug, "reason": f"gamma_error:{exc}"}
    if not isinstance(gamma, list) or not gamma:
        return [], {"poly_slug": poly_slug, "reason": "missing_polymarket_event"}

    poly_winner, poly_closed_ms = parse_polymarket_gamma_resolution(gamma[0])
    if poly_winner is None:
        return [], {"poly_slug": poly_slug, "reason": "polymarket_not_resolved"}
    if poly_winner != espn_winner:
        return [], {
            "poly_slug": poly_slug,
            "reason": f"winner_mismatch:espn={espn_winner}!=poly={poly_winner}",
        }
    mkt_meta = _extract_poly_moneyline_market(gamma[0], away_team, home_team)
    if not mkt_meta or not mkt_meta["away_token_id"]:
        return [], {"poly_slug": poly_slug, "reason": "missing_moneyline_tokens"}

    # 1. Strict PIT pre-tipoff prior (`<= tipoff - 180s`)
    pre_cutoff_ts = tipoff_ts - int(tipoff_freeze_seconds)
    try:
        pre_poly = _fetch_poly_pre_tipoff_price_snapshot(
            mkt_meta["away_token_id"], pre_cutoff_ts, fetch_fn=fetch_fn
        )
    except Exception as exc:
        return [], {"poly_slug": poly_slug, "reason": f"pre_poly_error:{exc}"}
    if pre_poly is None:
        return [], {"poly_slug": poly_slug, "reason": "missing_pre_tipoff_poly"}
    pre_kalshi = _fetch_kalshi_pre_tipoff_snapshot(
        date_iso, away_team, home_team, pre_cutoff_ts, fetch_fn=fetch_fn
    )
    if pre_kalshi is not None and pre_kalshi.get("kalshi_winner") not in (None, espn_winner):
        return [], {"poly_slug": poly_slug, "reason": "kalshi_winner_mismatch"}

    pregame_away_prob = float(pre_poly["poly_away_last_trade"])
    if pre_kalshi is not None and is_valid_prob(pre_kalshi.get("kalshi_away_mid")):
        pregame_away_prob = round(
            0.5 * (pregame_away_prob + float(pre_kalshi["kalshi_away_mid"])), 6
        )

    # 2. Fetch ESPN Play-by-Play and extract verified dead-ball checkpoints
    try:
        summ = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary?event={ev_id}"
        )
    except Exception as exc:
        return [], {"poly_slug": poly_slug, "reason": f"espn_summary_error:{exc}"}
    plays = summ.get("plays") or []
    checkpoints = extract_dead_ball_checkpoints(
        plays,
        min_secs_remaining=min_secs_remaining,
        dead_ball_buffer_secs=dead_ball_buffer_secs,
    )
    if not checkpoints:
        return [], {"poly_slug": poly_slug, "reason": "no_dead_ball_checkpoints"}

    min_wc = min(cp["checkpoint_wallclock_s"] for cp in checkpoints)
    max_wc = max(cp["next_play_wallclock_s"] for cp in checkpoints) + 1800

    # 3. Fetch Polymarket 1-minute live price series across the game
    poly_params = urllib.parse.urlencode(
        {
            "token_id": mkt_meta["away_token_id"],
            "start": str(min_wc - 300),
            "end": str(max_wc),
            "bucket_seconds": "60",
            "limit": "500",
        }
    )
    try:
        poly_live_raw = fetch_fn(
            f"https://data-api.polymarket.com/v2/prices-history?{poly_params}"
        )
    except Exception as exc:
        return [], {"poly_slug": poly_slug, "reason": f"poly_live_error:{exc}"}
    poly_pts: list[tuple[int, float]] = []
    for row in (poly_live_raw.get("data") if isinstance(poly_live_raw, dict) else []) or []:
        try:
            ts = int(row["timestamp"])
            px = float(row["price"])
        except (KeyError, TypeError, ValueError):
            continue
        if 0.01 < px < 0.99:
            poly_pts.append((ts, px))
    poly_pts.sort(key=lambda p: p[0])

    # 4. Fetch Kalshi 1-minute live candlesticks across the game
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away_team, home_team)
    away_ticker = f"{event_ticker}-{away_team}"
    kalshi_pts: list[tuple[int, float, float | None, float | None]] = []
    try:
        k_url = (
            f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
            f"markets/{away_ticker}/candlesticks?"
            + urllib.parse.urlencode(
                {
                    "start_ts": str(min_wc - 300),
                    "end_ts": str(max_wc),
                    "period_interval": "1",
                }
            )
        )
        k_raw = fetch_fn(k_url)
        for cand in (k_raw.get("candlesticks") if isinstance(k_raw, dict) else []) or []:
            end_ts = cand.get("end_period_ts")
            if not isinstance(end_ts, int):
                continue
            bid_raw = (cand.get("yes_bid") or {}).get("close_dollars")
            ask_raw = (cand.get("yes_ask") or {}).get("close_dollars")
            px_raw = (cand.get("price") or {}).get("close_dollars")
            bid = float(bid_raw) if bid_raw is not None else None
            ask = float(ask_raw) if ask_raw is not None else None
            px = float(px_raw) if px_raw is not None else None
            if bid is not None and ask is not None and 0.01 < bid < ask < 0.99:
                kalshi_pts.append((end_ts, round(0.5 * (bid + ask), 6), round(bid, 6), round(ask, 6)))
            elif px is not None and 0.01 < px < 0.99:
                kalshi_pts.append((end_ts, round(px, 6), round(bid, 6) if bid else None, round(ask, 6) if ask else None))
    except Exception:
        pass
    kalshi_pts.sort(key=lambda p: p[0])

    # 5. Match each dead-ball checkpoint strictly to 1m bars inside [window_start_s, window_end_s]
    out_rows: list[dict[str, Any]] = []
    for cp in checkpoints:
        w_start = cp["window_start_s"]
        w_end = cp["window_end_s"]
        in_win_poly = [p for p in poly_pts if w_start <= p[0] <= w_end]
        if not in_win_poly:
            continue
        # Use the earliest dead-ball Polymarket bar (closest to stoppage entry after buffer).
        poly_ts, poly_px = in_win_poly[0]

        # Match Kalshi 1m bar strictly inside [w_start, w_end] AND `end_period_ts <= poly_ts`
        # (never fall back to a future Kalshi candle after `poly_ts`!).
        prior_k = [k for k in kalshi_pts if w_start <= k[0] <= min(w_end, poly_ts)]
        k_match = prior_k[-1] if prior_k else None

        # Capture post-stoppage markout closest to `next_play_wallclock_s + 300s` (within ±60s).
        markout_target = cp["next_play_wallclock_s"] + 300
        post_poly = [
            p for p in poly_pts if (markout_target - 60) <= p[0] <= (markout_target + 60)
        ]
        if post_poly:
            post_match = min(post_poly, key=lambda p: (abs(p[0] - markout_target), p[0]))
            poly_post_5m_ts: int | None = post_match[0]
            poly_post_5m_px: float | None = post_match[1]
        else:
            poly_post_5m_ts = None
            poly_post_5m_px = None

        out_rows.append(
            {
                "schema_version": "monday.nba_inplay_checkpoint.v1",
                "data_fidelity": INPLAY_DATA_FIDELITY,
                "date_iso": date_iso,
                "poly_slug": poly_slug,
                "away_team": away_team,
                "home_team": home_team,
                "tipoff_utc_s": tipoff_ts,
                "settled_utc_ms": poly_closed_ms,
                "winner_team": espn_winner,
                "pregame_away_prob": pregame_away_prob,
                "ex_post_stoppage_conditioned": (cp["regime"] == "timeout"),
                **cp,
                "poly_live_ts": poly_ts,
                "poly_live_away_px": round(poly_px, 6),
                "poly_post_5m_ts": poly_post_5m_ts,
                "poly_post_5m_away_px": round(poly_post_5m_px, 6) if poly_post_5m_px is not None else None,
                "kalshi_live_candle_end_ts": k_match[0] if k_match else None,
                "kalshi_live_away_mid": k_match[1] if k_match else None,
                "kalshi_live_away_bid": k_match[2] if k_match else None,
                "kalshi_live_away_ask": k_match[3] if k_match else None,
            }
        )

    if not out_rows:
        return [], {"poly_slug": poly_slug, "reason": "no_aligned_dead_ball_bars"}
    return out_rows, None


def fetch_historical_inplay_dataset(
    start_date: str,
    end_date: str,
    out_path: Path,
    *,
    tipoff_freeze_seconds: int = 180,
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS,
    min_secs_remaining: int = 180,
    max_workers: int = 6,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch synchronized real historical NBA dead-ball checkpoints across ESPN, Poly, and Kalshi."""
    game_items: list[dict[str, Any]] = []
    excluded: list[dict[str, Any]] = []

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
            st_type = (comp.get("status") or {}).get("type") or {}
            if not st_type.get("completed") or st_type.get("state") != "post":
                continue
            away_c = next((c for c in comp.get("competitors") or [] if c.get("homeAway") == "away"), None)
            home_c = next((c for c in comp.get("competitors") or [] if c.get("homeAway") == "home"), None)
            if not away_c or not home_c:
                continue
            away_team = normalize_espn_team_abbr(str((away_c.get("team") or {}).get("abbreviation", "")))
            home_team = normalize_espn_team_abbr(str((home_c.get("team") or {}).get("abbreviation", "")))
            try:
                away_score = int(away_c.get("score"))
                home_score = int(home_c.get("score"))
            except (TypeError, ValueError):
                continue
            if away_score == home_score:
                continue
            tipoff_ts = _parse_iso_to_utc_s(comp.get("date") or ev.get("date"))
            if tipoff_ts is None:
                continue
            game_items.append(
                {
                    "date_iso": date_iso,
                    "away_team": away_team,
                    "home_team": home_team,
                    "espn_winner": away_team if away_score > home_score else home_team,
                    "tipoff_ts": tipoff_ts,
                    "ev_id": str(ev["id"]),
                }
            )

    workers = max(1, min(int(max_workers), len(game_items) or 1))
    all_rows: list[dict[str, Any]] = []
    if workers == 1:
        results = [
            _process_single_inplay_game(
                item,
                tipoff_freeze_seconds=tipoff_freeze_seconds,
                dead_ball_buffer_secs=dead_ball_buffer_secs,
                min_secs_remaining=min_secs_remaining,
                fetch_fn=fetch_fn,
            )
            for item in game_items
        ]
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [
                pool.submit(
                    _process_single_inplay_game,
                    item,
                    tipoff_freeze_seconds=tipoff_freeze_seconds,
                    dead_ball_buffer_secs=dead_ball_buffer_secs,
                    min_secs_remaining=min_secs_remaining,
                    fetch_fn=fetch_fn,
                )
                for item in game_items
            ]
            results = [f.result() for f in futs]

    for rows, exc_item in results:
        all_rows.extend(rows)
        if exc_item is not None:
            excluded.append(exc_item)

    all_rows.sort(key=lambda r: (r["tipoff_utc_s"], r["poly_slug"], r["checkpoint_wallclock_s"]))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_path.with_suffix(out_path.suffix + ".tmp")
    with tmp.open("w", encoding="utf-8") as fh:
        for row in all_rows:
            fh.write(json.dumps(row, sort_keys=True) + "\n")
    tmp.replace(out_path)

    games_covered = len({r["poly_slug"] for r in all_rows})
    regime_counts: dict[str, int] = {}
    for r in all_rows:
        reg = str(r["regime"])
        regime_counts[reg] = regime_counts.get(reg, 0) + 1

    return {
        "schema_version": "monday.nba_inplay_manifest.v1",
        "data_fidelity": INPLAY_DATA_FIDELITY,
        "start_date": start_date,
        "end_date": end_date,
        "games_covered": games_covered,
        "checkpoint_count": len(all_rows),
        "regime_counts": regime_counts,
        "excluded_games": len(excluded),
        "excluded_samples": excluded[:20],
        "dataset_path": str(out_path),
        "dataset_sha256": sha256_jcs_value(all_rows),
    }


def _eval_inplay_forecast_slice(
    rows: list[dict[str, Any]], spec: InPlayModelSpec
) -> dict[str, Any]:
    buckets: dict[str, list[tuple[float, float]]] = {
        "poly_live": [],
        "kalshi_live": [],
        "stern_gabel_redner": [],
        "inplay_fair_l2": [],
    }
    paired_stern: list[tuple[float, float, float]] = []  # (poly, stern, y)
    paired_l2: list[tuple[float, float, float]] = []  # (poly, l2, y)

    for r in rows:
        y = 1.0 if r["winner_team"] == r["away_team"] else 0.0
        p_poly = float(r["poly_live_away_px"])
        p_kalshi = r.get("kalshi_live_away_mid")
        p_stern = compute_stern_gabel_redner_prob(
            float(r["pregame_away_prob"]),
            int(r["score_diff"]),
            int(r["secs_remaining"]),
            spec=spec,
        )
        p_l2 = compute_inplay_fair_prob_l2(
            p_poly,
            kalshi_live_mid=float(p_kalshi) if is_valid_prob(p_kalshi) else None,
            stern_gr_prob=p_stern,
            spec=spec,
        )
        buckets["poly_live"].append((p_poly, y))
        buckets["stern_gabel_redner"].append((p_stern, y))
        paired_stern.append((p_poly, p_stern, y))
        if is_valid_prob(p_kalshi):
            buckets["kalshi_live"].append((float(p_kalshi), y))
        buckets["inplay_fair_l2"].append((p_l2, y))
        paired_l2.append((p_poly, p_l2, y))

    models: dict[str, Any] = {}
    for name, pairs in buckets.items():
        if not pairs:
            models[name] = {"n": 0, "brier": None, "log_loss": None}
            continue
        brier = sum((p - y) ** 2 for p, y in pairs) / len(pairs)
        ll = (
            sum(
                -(
                    y * math.log(min(max(p, 1e-6), 1.0 - 1e-6))
                    + (1.0 - y) * math.log(1.0 - min(max(p, 1e-6), 1.0 - 1e-6))
                )
                for p, y in pairs
            )
            / len(pairs)
        )
        models[name] = {"n": len(pairs), "brier": round(brier, 6), "log_loss": round(ll, 6)}

    def _paired_skill(triples: list[tuple[float, float, float]]) -> float | None:
        if not triples:
            return None
        b_p = sum((p - y) ** 2 for p, _, y in triples) / len(triples)
        b_m = sum((m - y) ** 2 for _, m, y in triples) / len(triples)
        return round(1.0 - (b_m / b_p), 6) if b_p > 0 else None

    return {
        "checkpoints": len(rows),
        "games": len({r["poly_slug"] for r in rows}),
        "models": models,
        "stern_brier_skill_vs_poly": _paired_skill(paired_stern),
        "l2_brier_skill_vs_poly": _paired_skill(paired_l2),
    }


def _simulate_inplay_arm(
    rows: list[dict[str, Any]],
    *,
    arm_name: str,
    spec: InPlayModelSpec,
    slippage_bps: int,
    allowed_regimes: tuple[str, ...] = ("halftime", "quarter_break"),
) -> dict[str, Any]:
    """Evaluate one strict-PIT in-play Taker arm over scheduled intermissions (`halftime`, `quarter_break`).

    Unscheduled `timeout` checkpoints require ex-post knowledge of stoppage length to guarantee
    a full 1-minute dead-ball bar, so they are excluded by default from strict-PIT trading arms
    and reported separately in `forecast_by_regime` as ex-post conditioned diagnostics.
    """
    slip_prob = slippage_bps / 10_000.0
    bt_spec = spec.to_backtest_spec()
    game_spent: dict[str, float] = {}
    trades: list[dict[str, Any]] = []

    for r in rows:
        if r["regime"] not in allowed_regimes:
            continue
        slug = str(r["poly_slug"])
        rem_budget = round(spec.max_per_game_usd - game_spent.get(slug, 0.0), 2)
        if rem_budget < 10.0:
            continue

        p_poly_away = float(r["poly_live_away_px"])
        p_kalshi_away = r.get("kalshi_live_away_mid")
        has_kalshi = is_valid_prob(p_kalshi_away)
        p_stern_away = compute_stern_gabel_redner_prob(
            float(r["pregame_away_prob"]),
            int(r["score_diff"]),
            int(r["secs_remaining"]),
            spec=spec,
        )
        raw_run_net = r.get("run_last_3m_net")
        run_net: int | None = int(raw_run_net) if raw_run_net is not None else None

        candidates: list[tuple[float, dict[str, Any]]] = []
        for is_away, team in ((True, r["away_team"]), (False, r["home_team"])):
            p_poly = p_poly_away if is_away else (1.0 - p_poly_away)
            p_stern = p_stern_away if is_away else (1.0 - p_stern_away)
            p_kalshi = (
                (float(p_kalshi_away) if is_away else (1.0 - float(p_kalshi_away)))
                if has_kalshi
                else None
            )
            # Team-specific trailing 3m run: negative means opponent just went on a big run (fade target!)
            team_run: int | None = (
                (run_net if is_away else -run_net) if run_net is not None else None
            )

            entry_ask = min(0.99, p_poly + slip_prob)
            if not is_valid_prob(entry_ask):
                continue
            v2_fee = polymarket_v2_taker_fee_per_share(
                entry_ask, spec.poly_taker_fee_rate, spec.poly_taker_fee_exponent
            )
            eff_cost = entry_ask + v2_fee

            if arm_name == "inplay_kalshi_l2_taker":
                if p_kalshi is None:
                    continue
                fair_p = compute_inplay_fair_prob_l2(
                    p_poly, kalshi_live_mid=p_kalshi, stern_gr_prob=p_stern, spec=spec
                )
                net_edge = fair_p - eff_cost
                triggered = (
                    net_edge >= spec.min_net_taker_edge_prob
                    and p_kalshi >= eff_cost + 0.005
                )
            elif arm_name == "inplay_raw_kalshi_control":
                if p_kalshi is None:
                    continue
                fair_p = p_kalshi
                net_edge = fair_p - eff_cost
                triggered = net_edge >= spec.min_net_taker_edge_prob
            elif arm_name == "inplay_stern_gr_taker":
                # Trade halftime or post-scoring-run dead-ball mispricings where Stern-GR
                # exceeds market + V2 fee (captures both halftime leader underreaction and
                # scoring-run overreaction fades; direction attributed in report).
                fair_p = p_stern
                net_edge = fair_p - eff_cost
                run_or_half = (r["regime"] == "halftime") or (
                    team_run is not None and team_run <= -spec.min_run_fade_pts
                )
                triggered = run_or_half and (net_edge >= spec.min_stern_taker_edge_prob)
            else:
                raise ValueError(f"Unknown in-play arm: {arm_name}")

            if not triggered:
                continue
            notional = min(rem_budget, compute_fractional_kelly_usd(fair_p, eff_cost, bt_spec))
            if notional < 10.0:
                continue

            post_px_away = r.get("poly_post_5m_away_px")
            markout_5m_bps = None
            if is_valid_prob(post_px_away):
                post_px = float(post_px_away) if is_away else (1.0 - float(post_px_away))
                markout_5m_bps = round((post_px - p_poly) * 10_000.0, 2)

            team_score_diff = int(r["score_diff"]) if is_away else -int(r["score_diff"])
            candidates.append(
                (
                    net_edge,
                    {
                        "poly_slug": slug,
                        "date_iso": r["date_iso"],
                        "regime": r["regime"],
                        "settled_utc_ms": r.get("settled_utc_ms"),
                        "team": team,
                        "team_score_diff": team_score_diff,
                        "won": (team == r["winner_team"]),
                        "entry_ask": round(entry_ask, 6),
                        "v2_fee": round(v2_fee, 6),
                        "fair_prob": round(fair_p, 6),
                        "net_edge": round(net_edge, 6),
                        "notional_usd": round(notional, 2),
                        "markout_5m_bps": markout_5m_bps,
                    },
                )
            )

        if not candidates:
            continue
        candidates.sort(key=lambda c: c[0], reverse=True)
        chosen = candidates[0][1]
        shares = chosen["notional_usd"] / chosen["entry_ask"]
        fee_usd = shares * chosen["v2_fee"]
        cost_usd = chosen["notional_usd"] + fee_usd
        payout = shares if chosen["won"] else 0.0
        pnl = round(payout - cost_usd, 4)
        chosen["pnl_usd"] = pnl
        chosen["fee_usd"] = round(fee_usd, 4)
        trades.append(chosen)
        game_spent[slug] = round(game_spent.get(slug, 0.0) + chosen["notional_usd"], 2)

    # Aggregate realized PnL by game settlement event (`poly_slug`) before computing drawdown.
    by_game: dict[str, dict[str, Any]] = {}
    for t in trades:
        slug = t["poly_slug"]
        ev = by_game.setdefault(
            slug,
            {"poly_slug": slug, "settled_utc_ms": t["settled_utc_ms"], "pnl_usd": 0.0},
        )
        ev["pnl_usd"] = round(float(ev["pnl_usd"]) + float(t["pnl_usd"]), 4)

    game_events = list(by_game.values())
    if not game_events:
        max_dd_pct: float | None = 0.0
        drawdown_basis = "settled_utc_ms"
    elif all(ev["settled_utc_ms"] is not None for ev in game_events):
        game_events.sort(key=lambda ev: (int(ev["settled_utc_ms"]), str(ev["poly_slug"])))
        nav = spec.reference_capital_usd
        peak_nav = nav
        max_dd = 0.0
        for ev in game_events:
            nav += float(ev["pnl_usd"])
            if nav > peak_nav:
                peak_nav = nav
            dd = ((peak_nav - nav) / peak_nav) * 100.0 if peak_nav > 0 else 0.0
            if dd > max_dd:
                max_dd = dd
        max_dd_pct = round(max_dd, 4)
        drawdown_basis = "settled_utc_ms"
    else:
        max_dd_pct = None
        drawdown_basis = "unavailable_missing_settled_utc_ms"

    total_notional = round(sum(t["notional_usd"] for t in trades), 4)
    total_pnl = round(sum(t["pnl_usd"] for t in trades), 4)
    total_fees = round(sum(t["fee_usd"] for t in trades), 4)
    wins = sum(1 for t in trades if t["won"])
    leader_buy_trades = sum(1 for t in trades if t["team_score_diff"] > 0)
    trailer_fade_trades = sum(1 for t in trades if t["team_score_diff"] < 0)
    # Compute binomial z-score strictly over ONE independent pre-defined observation per traded game
    # (the earliest chronological trade in each game) so correlated multi-checkpoint fills in the
    # same game cannot artificially inflate statistical significance.
    first_trade_by_game: dict[str, dict[str, Any]] = {}
    for t in trades:
        if t["poly_slug"] not in first_trade_by_game:
            first_trade_by_game[t["poly_slug"]] = t
    indep_trades = list(first_trade_by_game.values())
    indep_wins = sum(1 for t in indep_trades if t["won"])
    exp_wins = sum(t["entry_ask"] for t in indep_trades)
    var_wins = sum(t["entry_ask"] * (1.0 - t["entry_ask"]) for t in indep_trades)
    binomial_z = (
        round((indep_wins - exp_wins) / math.sqrt(var_wins), 3) if var_wins > 0 else None
    )
    markouts = [t["markout_5m_bps"] for t in trades if t["markout_5m_bps"] is not None]
    return {
        "arm": arm_name,
        "slippage_bps": slippage_bps,
        "trades": len(trades),
        "leader_buy_trades": leader_buy_trades,
        "trailer_fade_trades": trailer_fade_trades,
        "games_traded": len(game_events),
        "wins": wins,
        "win_rate": round(wins / len(trades), 4) if trades else None,
        "mean_entry_ask": (
            round(sum(t["entry_ask"] for t in trades) / len(trades), 4) if trades else None
        ),
        "binomial_z_vs_entry": binomial_z,
        "total_notional_usd": total_notional,
        "total_fees_usd": total_fees,
        "total_pnl_usd": total_pnl,
        "roi_on_notional_pct": (
            round((total_pnl / total_notional) * 100.0, 4) if total_notional > 0 else None
        ),
        "return_on_capital_pct": round((total_pnl / spec.reference_capital_usd) * 100.0, 4),
        "max_drawdown_pct": max_dd_pct,
        "drawdown_basis": drawdown_basis,
        "mean_markout_5m_bps": (
            round(sum(markouts) / len(markouts), 2) if markouts else None
        ),
    }


def run_inplay_backtest(
    dataset_path: Path,
    *,
    spec: InPlayModelSpec | None = None,
    slippage_bps_list: tuple[int, ...] = (0, 50, 100, 150),
) -> dict[str, Any]:
    """Verify dead-ball PIT invariants and evaluate live in-play models & arms chronologically."""
    cfg = spec or InPlayModelSpec()
    if not dataset_path.is_file():
        raise FileNotFoundError(f"Missing in-play dataset: {dataset_path}")

    rows: list[dict[str, Any]] = []
    with dataset_path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            rec = json.loads(stripped)
            cp_wc = int(rec["checkpoint_wallclock_s"])
            nxt_wc = int(rec["next_play_wallclock_s"])
            w_start = cp_wc + cfg.dead_ball_buffer_secs
            w_end = nxt_wc - cfg.dead_ball_buffer_secs
            if w_end < w_start:
                raise ValueError(
                    f"Dead-ball window too short at line {line_no} ({rec.get('poly_slug')})"
                )
            p_ts = int(rec["poly_live_ts"])
            if not (w_start <= p_ts <= w_end):
                raise ValueError(
                    f"PIT dead-ball violation at line {line_no}: poly_live_ts={p_ts} "
                    f"outside [{w_start}, {w_end}]"
                )
            k_mid = rec.get("kalshi_live_away_mid")
            k_ts = rec.get("kalshi_live_candle_end_ts")
            if is_valid_prob(k_mid):
                if k_ts is None or not (w_start <= int(k_ts) <= w_end):
                    raise ValueError(
                        f"PIT dead-ball violation at line {line_no}: kalshi_live_candle_end_ts={k_ts} "
                        f"outside [{w_start}, {w_end}]"
                    )
                if int(k_ts) > p_ts:
                    raise ValueError(
                        f"PIT look-ahead violation at line {line_no}: kalshi_live_candle_end_ts={k_ts} "
                        f"> poly_live_ts={p_ts}"
                    )
            rows.append(rec)

    if not rows:
        raise ValueError(f"In-play dataset is empty: {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), str(r["poly_slug"]), int(r["checkpoint_wallclock_s"])))

    # Chronological game-disjoint split (no game straddles early/late OOS halves!)
    ordered_games = list(dict.fromkeys(str(r["poly_slug"]) for r in rows))
    split_game_idx = len(ordered_games) // 2
    early_games = set(ordered_games[:split_game_idx])
    early_rows = [r for r in rows if r["poly_slug"] in early_games]
    late_oos_rows = [r for r in rows if r["poly_slug"] not in early_games]

    by_regime: dict[str, Any] = {}
    for reg in ("halftime", "quarter_break", "timeout"):
        reg_rows = [r for r in rows if r["regime"] == reg]
        if reg_rows:
            by_regime[reg] = _eval_inplay_forecast_slice(reg_rows, cfg)

    arms_full: list[dict[str, Any]] = []
    arms_oos: list[dict[str, Any]] = []
    for slip_bps in slippage_bps_list:
        for arm_name in (
            "inplay_kalshi_l2_taker",
            "inplay_stern_gr_taker",
            "inplay_raw_kalshi_control",
        ):
            arms_full.append(
                _simulate_inplay_arm(rows, arm_name=arm_name, spec=cfg, slippage_bps=slip_bps)
            )
            arms_oos.append(
                _simulate_inplay_arm(
                    late_oos_rows, arm_name=arm_name, spec=cfg, slippage_bps=slip_bps
                )
            )

    report = {
        "schema_version": "monday.nba_inplay_backtest_report.v1",
        "execution_mode": cfg.execution_mode,
        "data_fidelity": INPLAY_DATA_FIDELITY,
        "trading_arm_regimes": ["halftime", "quarter_break"],
        "timeout_conditioning_note": (
            "Unscheduled `timeout` checkpoints are filtered ex-post on stoppage span (`>= 2 * dead_ball_buffer_secs`) "
            "and are therefore excluded from strict-PIT trading arms (`arms_full`, `arms_late_oos_half`) "
            "and reported only as ex-post conditioned forecast diagnostics in `forecast_by_regime`."
        ),
        "maker_backtest_supported": False,
        "maker_unsupported_reason": (
            "1-minute historical bars do not establish L2 depth, queue position, or sub-second "
            "court-siding cancellation latency; use recorded live L2 tapes for Maker verification."
        ),
        "dataset_path": str(dataset_path),
        "dataset_sha256": sha256_jcs_value(rows),
        "spec_sha256": cfg.sha256(),
        "date_range": [rows[0]["date_iso"], rows[-1]["date_iso"]],
        "total_games": len(ordered_games),
        "total_checkpoints": len(rows),
        "forecast_full": _eval_inplay_forecast_slice(rows, cfg),
        "forecast_by_regime": by_regime,
        "forecast_chronological_game_split": {
            "early_half": _eval_inplay_forecast_slice(early_rows, cfg),
            "late_oos_half": _eval_inplay_forecast_slice(late_oos_rows, cfg),
        },
        "arms_full": arms_full,
        "arms_late_oos_half": arms_oos,
    }
    report["report_sha256"] = sha256_jcs_value(report)
    return report
