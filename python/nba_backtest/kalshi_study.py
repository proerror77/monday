"""Multi-month Kalshi 1-minute top-of-book falsification study for NBA live in-play strategies.

Evaluates the Halftime / Quarter-Break Favorite-Longshot Bias and Stern (1994) +
Gabel & Redner (2012) win-probability model across 200-400+ finalized NBA games using
Kalshi `KXNBAGAME` 1-minute candlesticks (real top-of-book `yes_bid`/`yes_ask` quotes,
exact `settlement_ts`) aligned with ESPN Play-by-Play UTC wallclock intermissions.

Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`). Explicitly stamped
`KALSHI_1M_TOP_OF_BOOK_NO_DEPTH`: real bid/ask quotes are preserved, but L2 order-book
depth beyond top-of-book and queue fill priority are unavailable.
"""

from __future__ import annotations

import concurrent.futures
import dataclasses
import json
import math
import urllib.parse
from pathlib import Path
from typing import Any

from .historical import _iter_dates, _parse_iso_to_utc_s
from .inplay import (
    DEAD_BALL_BUFFER_SECS,
    InPlayModelSpec,
    compute_stern_gabel_redner_prob,
    extract_dead_ball_checkpoints,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    build_kalshi_nba_event_ticker,
    compute_fractional_kelly_usd,
    is_valid_prob,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

KALSHI_STUDY_FIDELITY = "KALSHI_1M_TOP_OF_BOOK_NO_DEPTH"
SCHEDULED_INTERMISSIONS = ("halftime", "quarter_break")
KALSHI_TAKER_FEE_RATE = 0.07
POLYMARKET_V2_TAKER_FEE_RATE = 0.05


def _parse_kalshi_candle_quotes(
    cand: dict[str, Any],
) -> tuple[int, float, float, float] | None:
    """Return `(end_period_ts, bid, ask, mid)` only when a valid two-sided quote exists."""
    end_ts = cand.get("end_period_ts")
    if not isinstance(end_ts, int):
        return None
    bid_raw = (cand.get("yes_bid") or {}).get("close_dollars")
    ask_raw = (cand.get("yes_ask") or {}).get("close_dollars")
    if bid_raw is None or ask_raw is None:
        return None
    try:
        bid = float(bid_raw)
        ask = float(ask_raw)
    except (TypeError, ValueError):
        return None
    if not (math.isfinite(bid) and math.isfinite(ask) and 0.01 < bid < ask < 0.99):
        return None
    return (end_ts, round(bid, 6), round(ask, 6), round(0.5 * (bid + ask), 6))


def _parse_kalshi_candle_mid_or_price(cand: dict[str, Any]) -> tuple[int, float] | None:
    q = _parse_kalshi_candle_quotes(cand)
    if q is not None:
        return (q[0], q[3])
    end_ts = cand.get("end_period_ts")
    px_raw = (cand.get("price") or {}).get("close_dollars")
    if not isinstance(end_ts, int) or px_raw is None:
        return None
    try:
        px = float(px_raw)
    except (TypeError, ValueError):
        return None
    if not (math.isfinite(px) and 0.01 < px < 0.99):
        return None
    return (end_ts, round(px, 6))


def _process_single_kalshi_game(
    item: dict[str, Any],
    *,
    tipoff_freeze_seconds: int,
    dead_ball_buffer_secs: int,
    fetch_fn: Any,
) -> tuple[list[dict[str, Any]], dict[str, Any] | None]:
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

    # 1. Verify Kalshi event settlement across BOTH away and home markets fail-closed
    try:
        ke = fetch_fn(f"https://api.elections.kalshi.com/trade-api/v2/events/{event_ticker}")
    except Exception as exc:
        return [], {"event_ticker": event_ticker, "reason": f"kalshi_event_error:{exc}"}
    mkts = ke.get("markets") or []
    away_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == away_ticker), None)
    home_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == home_ticker), None)
    if not away_mkt or not home_mkt:
        return [], {"event_ticker": event_ticker, "reason": "missing_kalshi_markets"}
    if away_mkt.get("status") != "finalized" or home_mkt.get("status") != "finalized":
        return [], {"event_ticker": event_ticker, "reason": "kalshi_not_finalized"}
    away_res = str(away_mkt.get("result", "")).lower()
    home_res = str(home_mkt.get("result", "")).lower()
    if {away_res, home_res} != {"yes", "no"}:
        return [], {"event_ticker": event_ticker, "reason": "kalshi_ambiguous_result"}
    kalshi_winner = away_team if away_res == "yes" else home_team
    if kalshi_winner != espn_winner:
        return [], {
            "event_ticker": event_ticker,
            "reason": f"winner_mismatch:espn={espn_winner}!=kalshi={kalshi_winner}",
        }
    settled_utc_ms = _parse_iso_to_utc_ms(away_mkt.get("settlement_ts"))

    # 2. Fetch ESPN Play-by-Play and keep ONLY scheduled intermissions (`halftime`, `quarter_break`)
    try:
        summ = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary?event={ev_id}"
        )
    except Exception as exc:
        return [], {"event_ticker": event_ticker, "reason": f"espn_summary_error:{exc}"}
    all_cps = extract_dead_ball_checkpoints(
        summ.get("plays") or [],
        min_secs_remaining=180,
        dead_ball_buffer_secs=dead_ball_buffer_secs,
    )
    checkpoints = [cp for cp in all_cps if cp["regime"] in SCHEDULED_INTERMISSIONS]
    if not checkpoints:
        return [], {"event_ticker": event_ticker, "reason": "no_scheduled_intermissions"}

    # 3. Single Kalshi 1-minute candlestick fetch covering pre-tipoff through post-Q3-break markout
    pre_cutoff_ts = tipoff_ts - int(tipoff_freeze_seconds)
    fetch_start_ts = pre_cutoff_ts - 3600
    fetch_end_ts = max(cp["next_play_wallclock_s"] for cp in checkpoints) + 900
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
        return [], {"event_ticker": event_ticker, "reason": f"kalshi_candles_error:{exc}"}
    raw_candles = (kc_raw.get("candlesticks") if isinstance(kc_raw, dict) else []) or []
    if not raw_candles:
        return [], {"event_ticker": event_ticker, "reason": "empty_kalshi_candles"}

    quote_pts = [q for c in raw_candles if (q := _parse_kalshi_candle_quotes(c)) is not None]
    quote_pts.sort(key=lambda q: q[0])
    mid_pts = [m for c in raw_candles if (m := _parse_kalshi_candle_mid_or_price(c)) is not None]
    mid_pts.sort(key=lambda m: m[0])

    # Strict PIT pre-tipoff prior (`end_period_ts <= tipoff_ts - tipoff_freeze_seconds`)
    pre_mids = [m for m in mid_pts if m[0] <= pre_cutoff_ts]
    if not pre_mids:
        return [], {"event_ticker": event_ticker, "reason": "missing_pre_tipoff_kalshi"}
    pre_ts, pregame_away_prob = pre_mids[-1]

    out_rows: list[dict[str, Any]] = []
    for cp in checkpoints:
        w_start = cp["window_start_s"]
        w_end = cp["window_end_s"]
        in_win = [q for q in quote_pts if w_start <= q[0] <= w_end]
        if not in_win:
            continue
        k_ts, k_bid, k_ask, k_mid = in_win[0]

        markout_target = cp["next_play_wallclock_s"] + 300
        post_cands = [
            m for m in mid_pts if (markout_target - 60) <= m[0] <= (markout_target + 60)
        ]
        if post_cands:
            post_match = min(post_cands, key=lambda m: (abs(m[0] - markout_target), m[0]))
            post_5m_ts: int | None = post_match[0]
            post_5m_mid: float | None = post_match[1]
        else:
            post_5m_ts = None
            post_5m_mid = None

        out_rows.append(
            {
                "schema_version": "monday.nba_kalshi_intermission.v1",
                "data_fidelity": KALSHI_STUDY_FIDELITY,
                "date_iso": date_iso,
                "poly_slug": poly_slug,
                "kalshi_event_ticker": event_ticker,
                "away_team": away_team,
                "home_team": home_team,
                "tipoff_utc_s": tipoff_ts,
                "settled_utc_ms": settled_utc_ms,
                "winner_team": espn_winner,
                "pregame_candle_end_ts": pre_ts,
                "pregame_away_prob": pregame_away_prob,
                **cp,
                "kalshi_live_candle_end_ts": k_ts,
                "kalshi_away_bid": k_bid,
                "kalshi_away_ask": k_ask,
                "kalshi_away_mid": k_mid,
                "kalshi_spread_bps": round((k_ask - k_bid) * 10_000.0, 2),
                "kalshi_post_5m_ts": post_5m_ts,
                "kalshi_post_5m_away_mid": post_5m_mid,
            }
        )

    if not out_rows:
        return [], {"event_ticker": event_ticker, "reason": "no_two_sided_intermission_quotes"}
    return out_rows, None


def fetch_kalshi_inplay_study_dataset(
    start_date: str,
    end_date: str,
    out_path: Path,
    *,
    tipoff_freeze_seconds: int = 180,
    dead_ball_buffer_secs: int = DEAD_BALL_BUFFER_SECS,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch multi-month finalized NBA scheduled intermissions with real Kalshi 1m bid/ask quotes."""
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
            _process_single_kalshi_game(
                item,
                tipoff_freeze_seconds=tipoff_freeze_seconds,
                dead_ball_buffer_secs=dead_ball_buffer_secs,
                fetch_fn=fetch_fn,
            )
            for item in game_items
        ]
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [
                pool.submit(
                    _process_single_kalshi_game,
                    item,
                    tipoff_freeze_seconds=tipoff_freeze_seconds,
                    dead_ball_buffer_secs=dead_ball_buffer_secs,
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

    regime_counts: dict[str, int] = {}
    for r in all_rows:
        reg = str(r["regime"])
        regime_counts[reg] = regime_counts.get(reg, 0) + 1

    return {
        "schema_version": "monday.nba_kalshi_study_manifest.v1",
        "data_fidelity": KALSHI_STUDY_FIDELITY,
        "start_date": start_date,
        "end_date": end_date,
        "espn_completed_games": len(game_items),
        "games_covered": len({r["poly_slug"] for r in all_rows}),
        "checkpoint_count": len(all_rows),
        "regime_counts": regime_counts,
        "excluded_games": len(excluded),
        "excluded_samples": excluded[:20],
        "dataset_path": str(out_path),
        "dataset_sha256": sha256_jcs_value(all_rows),
    }


def _calibration_buckets_independent(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Compute independent per-game calibration buckets across favorite/underdog probabilities.

    Deduplicates `rows` to one pre-defined observation per game (the earliest chronological
    checkpoint per `poly_slug`, e.g. Q1 break before Q3 break) so correlated intra-game
    checkpoints never double-count outcomes or inflate binomial z-scores. For `[0.40-0.60)`
    only the away side is included so every bucket contains strictly independent game outcomes.
    """
    dedup_rows: list[dict[str, Any]] = []
    seen_games: set[str] = set()
    for r in rows:
        slug = str(r["poly_slug"])
        if slug in seen_games:
            continue
        seen_games.add(slug)
        dedup_rows.append(r)

    buckets: dict[str, list[tuple[float, float]]] = {
        "0.00-0.20": [],
        "0.20-0.40": [],
        "0.40-0.60": [],
        "0.60-0.80": [],
        "0.80-1.00": [],
    }
    def _bucket_name(p: float) -> str:
        if p < 0.20:
            return "0.00-0.20"
        if p < 0.40:
            return "0.20-0.40"
        if p < 0.60:
            return "0.40-0.60"
        if p < 0.80:
            return "0.60-0.80"
        return "0.80-1.00"

    for r in dedup_rows:
        p_away = round(float(r["kalshi_away_mid"]), 6)
        y_away = 1.0 if r["winner_team"] == r["away_team"] else 0.0
        p_home = round(1.0 - p_away, 6)
        y_home = 1.0 - y_away
        b_away = _bucket_name(p_away)
        b_home = _bucket_name(p_home)
        buckets[b_away].append((p_away, y_away))
        if b_home != b_away:
            buckets[b_home].append((p_home, y_home))

    out: list[dict[str, Any]] = []
    for name, pairs in buckets.items():
        if not pairs:
            out.append({"bucket": name, "n": 0, "market_mean": None, "actual_win_rate": None, "diff": None, "binomial_z": None})
            continue
        n = len(pairs)
        mean_p = sum(p for p, _ in pairs) / n
        wins = sum(y for _, y in pairs)
        actual = wins / n
        exp_w = sum(p for p, _ in pairs)
        var_w = sum(p * (1.0 - p) for p, _ in pairs)
        z = (wins - exp_w) / math.sqrt(var_w) if var_w > 0 else 0.0
        out.append(
            {
                "bucket": name,
                "n": n,
                "market_mean": round(mean_p, 4),
                "actual_win_rate": round(actual, 4),
                "diff": round(actual - mean_p, 4),
                "binomial_z": round(z, 3),
            }
        )
    return out


def _eval_sigma_brier(
    rows: list[dict[str, Any]],
    sigmas: tuple[float, ...],
    *,
    base_spec: InPlayModelSpec | None = None,
) -> dict[str, Any]:
    if not rows:
        return {"n": 0, "market_brier": None, "market_log_loss": None, "sigmas": {}}
    template_spec = base_spec or InPlayModelSpec()
    y_vals = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in rows]
    m_vals = [float(r["kalshi_away_mid"]) for r in rows]
    m_brier = sum((p - y) ** 2 for p, y in zip(m_vals, y_vals)) / len(rows)
    m_ll = (
        sum(
            -(
                y * math.log(min(max(p, 1e-6), 1.0 - 1e-6))
                + (1.0 - y) * math.log(1.0 - min(max(p, 1e-6), 1.0 - 1e-6))
            )
            for p, y in zip(m_vals, y_vals)
        )
        / len(rows)
    )
    sigma_out: dict[str, Any] = {}
    for sig in sigmas:
        sp = dataclasses.replace(template_spec, sigma_full_pts=sig)
        s_vals = [
            compute_stern_gabel_redner_prob(
                float(r["pregame_away_prob"]),
                int(r["score_diff"]),
                int(r["secs_remaining"]),
                spec=sp,
            )
            for r in rows
        ]
        s_brier = sum((p - y) ** 2 for p, y in zip(s_vals, y_vals)) / len(rows)
        s_ll = (
            sum(
                -(
                    y * math.log(min(max(p, 1e-6), 1.0 - 1e-6))
                    + (1.0 - y) * math.log(1.0 - min(max(p, 1e-6), 1.0 - 1e-6))
                )
                for p, y in zip(s_vals, y_vals)
            )
            / len(rows)
        )
        sigma_out[f"{sig:.1f}"] = {
            "brier": round(s_brier, 6),
            "log_loss": round(s_ll, 6),
            "brier_skill_vs_market": round(1.0 - (s_brier / m_brier), 6) if m_brier > 0 else None,
        }
    return {
        "n": len(rows),
        "games": len({r["poly_slug"] for r in rows}),
        "market_brier": round(m_brier, 6),
        "market_log_loss": round(m_ll, 6),
        "sigmas": sigma_out,
    }


def _simulate_real_ask_arm(
    rows: list[dict[str, Any]],
    *,
    arm_label: str,
    spec: InPlayModelSpec,
    fee_rate: float,
    extra_slippage_bps: int,
    allowed_regimes: tuple[str, ...] = ("halftime",),
) -> dict[str, Any]:
    """Backtest Stern-GR using REAL Kalshi top-of-book ask quotes (`yes_ask` / `1 - yes_bid`)."""
    extra_slip = extra_slippage_bps / 10_000.0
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
        p_stern_away = compute_stern_gabel_redner_prob(
            float(r["pregame_away_prob"]),
            int(r["score_diff"]),
            int(r["secs_remaining"]),
            spec=spec,
        )
        away_ask_raw = float(r["kalshi_away_ask"])
        home_ask_raw = round(1.0 - float(r["kalshi_away_bid"]), 6)

        candidates: list[tuple[float, dict[str, Any]]] = []
        for is_away, team, raw_ask in (
            (True, r["away_team"], away_ask_raw),
            (False, r["home_team"], home_ask_raw),
        ):
            p_stern = p_stern_away if is_away else (1.0 - p_stern_away)
            entry_ask = min(0.99, raw_ask + extra_slip)
            if not is_valid_prob(entry_ask):
                continue
            fee = polymarket_v2_taker_fee_per_share(entry_ask, fee_rate, 1.0)
            eff_cost = entry_ask + fee
            net_edge = p_stern - eff_cost
            if net_edge < spec.min_stern_taker_edge_prob:
                continue
            notional = min(rem_budget, compute_fractional_kelly_usd(p_stern, eff_cost, bt_spec))
            if notional < 10.0:
                continue
            mid_entry = float(r["kalshi_away_mid"]) if is_away else (1.0 - float(r["kalshi_away_mid"]))
            post_mid_away = r.get("kalshi_post_5m_away_mid")
            markout_5m_bps = None
            if is_valid_prob(post_mid_away):
                post_mid = float(post_mid_away) if is_away else (1.0 - float(post_mid_away))
                markout_5m_bps = round((post_mid - mid_entry) * 10_000.0, 2)
            team_score_diff = int(r["score_diff"]) if is_away else -int(r["score_diff"])
            candidates.append(
                (
                    net_edge,
                    {
                        "poly_slug": slug,
                        "settled_utc_ms": r.get("settled_utc_ms"),
                        "team": team,
                        "team_score_diff": team_score_diff,
                        "won": (team == r["winner_team"]),
                        "entry_ask": round(entry_ask, 6),
                        "fee_per_share": round(fee, 6),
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
        fee_usd = shares * chosen["fee_per_share"]
        cost_usd = chosen["notional_usd"] + fee_usd
        payout = shares if chosen["won"] else 0.0
        chosen["pnl_usd"] = round(payout - cost_usd, 4)
        chosen["fee_usd"] = round(fee_usd, 4)
        trades.append(chosen)
        game_spent[slug] = round(game_spent.get(slug, 0.0) + chosen["notional_usd"], 2)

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

    first_by_game: dict[str, dict[str, Any]] = {}
    for t in trades:
        if t["poly_slug"] not in first_by_game:
            first_by_game[t["poly_slug"]] = t
    indep = list(first_by_game.values())
    indep_wins = sum(1 for t in indep if t["won"])
    exp_wins = sum(t["entry_ask"] for t in indep)
    var_wins = sum(t["entry_ask"] * (1.0 - t["entry_ask"]) for t in indep)
    binomial_z = (
        round((indep_wins - exp_wins) / math.sqrt(var_wins), 3) if var_wins > 0 else None
    )

    total_notional = round(sum(t["notional_usd"] for t in trades), 4)
    total_pnl = round(sum(t["pnl_usd"] for t in trades), 4)
    total_fees = round(sum(t["fee_usd"] for t in trades), 4)
    wins = sum(1 for t in trades if t["won"])
    markouts = [t["markout_5m_bps"] for t in trades if t["markout_5m_bps"] is not None]
    return {
        "arm": arm_label,
        "regimes": list(allowed_regimes),
        "fee_rate": fee_rate,
        "extra_slippage_bps": extra_slippage_bps,
        "trades": len(trades),
        "games_traded": len(game_events),
        "leader_buy_trades": sum(1 for t in trades if t["team_score_diff"] > 0),
        "trailer_fade_trades": sum(1 for t in trades if t["team_score_diff"] < 0),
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


def run_kalshi_inplay_falsification_study(
    dataset_path: Path,
    *,
    spec: InPlayModelSpec | None = None,
    tipoff_freeze_seconds: int = 180,
    sigmas: tuple[float, ...] = (12.0, 13.5, 14.0, 15.0, 16.0),
) -> dict[str, Any]:
    """Run multi-month strict-PIT calibration & real-ask falsification study on Kalshi data."""
    cfg = spec or InPlayModelSpec()
    if not dataset_path.is_file():
        raise FileNotFoundError(f"Missing Kalshi study dataset: {dataset_path}")

    rows: list[dict[str, Any]] = []
    with dataset_path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            rec = json.loads(stripped)
            if rec.get("regime") not in SCHEDULED_INTERMISSIONS:
                raise ValueError(
                    f"Unexpected non-intermission regime at line {line_no}: {rec.get('regime')}"
                )
            tipoff_ts = int(rec["tipoff_utc_s"])
            pre_ts = int(rec["pregame_candle_end_ts"])
            if pre_ts > tipoff_ts - tipoff_freeze_seconds:
                raise ValueError(
                    f"Pre-game PIT violation at line {line_no}: pregame_candle_end_ts={pre_ts} "
                    f"> cutoff={tipoff_ts - tipoff_freeze_seconds}"
                )
            w_start = int(rec["checkpoint_wallclock_s"]) + cfg.dead_ball_buffer_secs
            w_end = int(rec["next_play_wallclock_s"]) - cfg.dead_ball_buffer_secs
            k_ts = int(rec["kalshi_live_candle_end_ts"])
            if w_end < w_start or not (w_start <= k_ts <= w_end):
                raise ValueError(
                    f"Dead-ball PIT violation at line {line_no}: kalshi_live_candle_end_ts={k_ts} "
                    f"outside [{w_start}, {w_end}]"
                )
            bid = float(rec["kalshi_away_bid"])
            ask = float(rec["kalshi_away_ask"])
            if not (0.01 < bid < ask < 0.99):
                raise ValueError(
                    f"Invalid two-sided quote at line {line_no}: bid={bid}, ask={ask}"
                )
            rows.append(rec)

    if not rows:
        raise ValueError(f"Kalshi study dataset is empty: {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), str(r["poly_slug"]), int(r["checkpoint_wallclock_s"])))
    ordered_games = list(dict.fromkeys(str(r["poly_slug"]) for r in rows))
    n_games = len(ordered_games)
    t1 = n_games // 3
    t2 = (2 * n_games) // 3
    p1_games = set(ordered_games[:t1])
    p2_games = set(ordered_games[t1:t2])
    p3_games = set(ordered_games[t2:])

    ht_rows = [r for r in rows if r["regime"] == "halftime"]
    qb_rows = [r for r in rows if r["regime"] == "quarter_break"]
    p1_ht = [r for r in ht_rows if r["poly_slug"] in p1_games]
    p2_ht = [r for r in ht_rows if r["poly_slug"] in p2_games]
    p3_ht = [r for r in ht_rows if r["poly_slug"] in p3_games]
    p3_all = [r for r in rows if r["poly_slug"] in p3_games]

    arms_full = [
        _simulate_real_ask_arm(
            rows,
            arm_label="halftime_stern_kalshi_fee",
            spec=cfg,
            fee_rate=KALSHI_TAKER_FEE_RATE,
            extra_slippage_bps=0,
            allowed_regimes=("halftime",),
        ),
        _simulate_real_ask_arm(
            rows,
            arm_label="halftime_stern_poly_v2_fee_proxy",
            spec=cfg,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            extra_slippage_bps=0,
            allowed_regimes=("halftime",),
        ),
        _simulate_real_ask_arm(
            rows,
            arm_label="halftime_stern_poly_v2_fee_proxy_slip50",
            spec=cfg,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            extra_slippage_bps=50,
            allowed_regimes=("halftime",),
        ),
        _simulate_real_ask_arm(
            rows,
            arm_label="all_intermissions_stern_poly_v2_fee_proxy",
            spec=cfg,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            extra_slippage_bps=0,
            allowed_regimes=SCHEDULED_INTERMISSIONS,
        ),
    ]
    arms_late_third_oos = [
        _simulate_real_ask_arm(
            p3_all,
            arm_label="halftime_stern_kalshi_fee",
            spec=cfg,
            fee_rate=KALSHI_TAKER_FEE_RATE,
            extra_slippage_bps=0,
            allowed_regimes=("halftime",),
        ),
        _simulate_real_ask_arm(
            p3_all,
            arm_label="halftime_stern_poly_v2_fee_proxy",
            spec=cfg,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            extra_slippage_bps=0,
            allowed_regimes=("halftime",),
        ),
        _simulate_real_ask_arm(
            p3_all,
            arm_label="halftime_stern_poly_v2_fee_proxy_slip50",
            spec=cfg,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
            extra_slippage_bps=50,
            allowed_regimes=("halftime",),
        ),
    ]

    spreads = [float(r["kalshi_spread_bps"]) for r in ht_rows if r.get("kalshi_spread_bps") is not None]
    spreads.sort()
    median_ht_spread_bps = round(spreads[len(spreads) // 2], 2) if spreads else None

    report = {
        "schema_version": "monday.nba_kalshi_falsification_report.v1",
        "execution_mode": cfg.execution_mode,
        "data_fidelity": KALSHI_STUDY_FIDELITY,
        "dataset_path": str(dataset_path),
        "dataset_sha256": sha256_jcs_value(rows),
        "spec_sha256": cfg.sha256(),
        "date_range": [rows[0]["date_iso"], rows[-1]["date_iso"]],
        "total_games": n_games,
        "total_checkpoints": len(rows),
        "halftime_games": len(ht_rows),
        "quarter_break_checkpoints": len(qb_rows),
        "median_halftime_spread_bps": median_ht_spread_bps,
        "halftime_calibration_buckets": _calibration_buckets_independent(ht_rows),
        "quarter_break_calibration_buckets": _calibration_buckets_independent(qb_rows),
        "sigma_sensitivity_halftime_full": _eval_sigma_brier(ht_rows, sigmas, base_spec=cfg),
        "sigma_sensitivity_halftime_tertiles": {
            "period_1_early": _eval_sigma_brier(p1_ht, sigmas, base_spec=cfg),
            "period_2_mid": _eval_sigma_brier(p2_ht, sigmas, base_spec=cfg),
            "period_3_late_oos": _eval_sigma_brier(p3_ht, sigmas, base_spec=cfg),
        },
        "sigma_sensitivity_quarter_break_full": _eval_sigma_brier(qb_rows, sigmas, base_spec=cfg),
        "arms_full": arms_full,
        "arms_late_third_oos": arms_late_third_oos,
    }
    report["report_sha256"] = sha256_jcs_value(report)
    return report
