"""Real-data historical NBA trade-only dataset fetcher and PIT backtest evaluator.

Fetches finalized NBA games across ESPN Scoreboard/Summary, Kalshi `KXNBAGAME`
candlesticks, and Polymarket Gamma + Data API v2 trades, enforcing strict point-in-time
cutoffs (`timestamp <= tipoff_utc_s - tipoff_freeze_seconds`) before game start.

Explicitly stamped `TRADE_ONLY_NO_HISTORICAL_L2_DEPTH`: historical Polymarket trades do
not establish L2 order-book depth or maker queue fill probabilities. Maker execution is
reported as unsupported on historical trade-only data; taker diagnostics apply explicit
Polymarket V2 parabolic fees plus configurable slippage stress tiers.
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import json
import math
import urllib.parse
from pathlib import Path
from typing import Any

from .settlement import (
    fetch_json_https,
    is_full_game_moneyline_market,
    nba_team_code_from_label,
    parse_polymarket_gamma_resolution,
)
from .spec import (
    NbaBacktestSpec,
    build_kalshi_nba_event_ticker,
    compute_fair_prob_l2,
    compute_fractional_kelly_usd,
    devig_two_way_moneylines,
    is_valid_prob,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

TRADE_ONLY_FIDELITY = "TRADE_ONLY_NO_HISTORICAL_L2_DEPTH"


def _parse_iso_to_utc_s(raw: str | None) -> int | None:
    if not raw:
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return int(parsed.timestamp())


def _iter_dates(start_date: str, end_date: str) -> list[str]:
    start = dt.date.fromisoformat(start_date)
    end = dt.date.fromisoformat(end_date)
    if end < start:
        raise ValueError(f"end_date ({end_date}) must be >= start_date ({start_date})")
    out: list[str] = []
    cur = start
    while cur <= end:
        out.append(cur.isoformat())
        cur += dt.timedelta(days=1)
    return out


def _extract_poly_moneyline_market(
    event_payload: dict[str, Any], away_team: str, home_team: str
) -> dict[str, Any] | None:
    for mkt in event_payload.get("markets") or []:
        if not is_full_game_moneyline_market(mkt):
            continue
        raw_outcomes = mkt.get("outcomes")
        raw_tokens = mkt.get("clobTokenIds")
        if isinstance(raw_outcomes, str):
            raw_outcomes = json.loads(raw_outcomes)
        if isinstance(raw_tokens, str):
            raw_tokens = json.loads(raw_tokens)
        if not (
            isinstance(raw_outcomes, list)
            and isinstance(raw_tokens, list)
            and len(raw_outcomes) == 2
            and len(raw_tokens) == 2
        ):
            continue
        t0 = nba_team_code_from_label(str(raw_outcomes[0]))
        t1 = nba_team_code_from_label(str(raw_outcomes[1]))
        if {t0, t1} != {away_team, home_team}:
            continue
        away_idx = 0 if t0 == away_team else 1
        home_idx = 1 - away_idx
        return {
            "condition_id": str(mkt.get("conditionId") or ""),
            "away_token_id": str(raw_tokens[away_idx]),
            "home_token_id": str(raw_tokens[home_idx]),
            "volume_usd": float(mkt.get("volume") or 0.0),
            "closed": bool(mkt.get("closed", False)),
        }
    return None


def _fetch_poly_pre_tipoff_price_snapshot(
    away_token_id: str,
    cutoff_ts: int,
    *,
    fetch_fn: Any = fetch_json_https,
    lookback_secs: int = 10_800,
) -> dict[str, Any] | None:
    """Fetch Polymarket Data API v2 1-minute price history strictly `timestamp <= cutoff_ts`."""
    start_ts = cutoff_ts - lookback_secs
    params = urllib.parse.urlencode(
        {
            "token_id": away_token_id,
            "start": str(start_ts),
            "end": str(cutoff_ts),
            "bucket_seconds": "60",
            "limit": "500",
        }
    )
    url = f"https://data-api.polymarket.com/v2/prices-history?{params}"
    payload = fetch_fn(url)
    rows = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(rows, list) or not rows:
        return None

    points: list[tuple[int, float]] = []
    for row in rows:
        try:
            ts = int(row["timestamp"])
            px = float(row["price"])
        except (KeyError, TypeError, ValueError):
            continue
        if ts <= cutoff_ts and 0.01 < px < 0.99:
            points.append((ts, px))

    if not points:
        return None
    points.sort(key=lambda item: item[0])
    latest_ts, latest_prob = points[-1]
    window_start = latest_ts - 1800
    window_probs = [px for ts, px in points if ts >= window_start]
    mean_30m = sum(window_probs) / len(window_probs) if window_probs else latest_prob
    return {
        "poly_trade_ts": latest_ts,
        "poly_away_last_trade": round(latest_prob, 6),
        "poly_away_mean_30m": round(mean_30m, 6),
        "poly_pre_tipoff_point_count": len(points),
    }


def _fetch_kalshi_pre_tipoff_snapshot(
    date_iso: str,
    away_team: str,
    home_team: str,
    cutoff_ts: int,
    *,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any] | None:
    """Fetch Kalshi KXNBAGAME pre-tipoff candlestick strictly `end_period_ts <= cutoff_ts`."""
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away_team, home_team)
    away_ticker = f"{event_ticker}-{away_team}"
    try:
        ev = fetch_fn(f"https://api.elections.kalshi.com/trade-api/v2/events/{event_ticker}")
    except Exception:
        return None

    kalshi_winner: str | None = None
    for m in ev.get("markets") or []:
        tkr = str(m.get("ticker", "")).upper()
        res = str(m.get("result", "")).lower()
        if tkr == away_ticker and res in ("yes", "no"):
            kalshi_winner = away_team if res == "yes" else home_team

    # Try 1-minute candles first inside the final 3h pre-tipoff window; fallback to 60-min candles.
    best_candle: dict[str, Any] | None = None
    for period_interval, lookback in ((1, 3 * 3600), (60, 24 * 3600)):
        start_ts = cutoff_ts - lookback
        url = (
            f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
            f"markets/{away_ticker}/candlesticks?"
            + urllib.parse.urlencode(
                {
                    "start_ts": str(start_ts),
                    "end_ts": str(cutoff_ts),
                    "period_interval": str(period_interval),
                }
            )
        )
        try:
            payload = fetch_fn(url)
        except Exception:
            continue
        candles = [
            c
            for c in (payload.get("candlesticks") or [])
            if isinstance(c.get("end_period_ts"), int) and int(c["end_period_ts"]) <= cutoff_ts
        ]
        if candles:
            candles.sort(key=lambda c: int(c["end_period_ts"]))
            # Pick the most recent candle that has a valid quote or trade price.
            for cand in reversed(candles):
                bid_raw = (cand.get("yes_bid") or {}).get("close_dollars")
                ask_raw = (cand.get("yes_ask") or {}).get("close_dollars")
                px_raw = (cand.get("price") or {}).get("close_dollars")
                bid = float(bid_raw) if bid_raw is not None else None
                ask = float(ask_raw) if ask_raw is not None else None
                px = float(px_raw) if px_raw is not None else None
                if (
                    bid is not None
                    and ask is not None
                    and 0.01 < bid < ask < 0.99
                ):
                    best_candle = {
                        "kalshi_event_ticker": event_ticker,
                        "kalshi_candle_end_ts": int(cand["end_period_ts"]),
                        "kalshi_period_interval_min": period_interval,
                        "kalshi_away_bid": round(bid, 6),
                        "kalshi_away_ask": round(ask, 6),
                        "kalshi_away_mid": round(0.5 * (bid + ask), 6),
                        "kalshi_winner": kalshi_winner,
                    }
                    break
                if px is not None and 0.01 < px < 0.99:
                    best_candle = {
                        "kalshi_event_ticker": event_ticker,
                        "kalshi_candle_end_ts": int(cand["end_period_ts"]),
                        "kalshi_period_interval_min": period_interval,
                        "kalshi_away_bid": round(bid, 6) if bid is not None else None,
                        "kalshi_away_ask": round(ask, 6) if ask is not None else None,
                        "kalshi_away_mid": round(px, 6),
                        "kalshi_winner": kalshi_winner,
                    }
                    break
        if best_candle is not None:
            break
    return best_candle


def _process_single_historical_game(
    item: dict[str, Any],
    *,
    tipoff_freeze_seconds: int,
    fetch_fn: Any,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    date_iso = item["date_iso"]
    away_team = item["away_team"]
    home_team = item["home_team"]
    away_score = item["away_score"]
    home_score = item["home_score"]
    espn_winner = item["espn_winner"]
    tipoff_ts = item["tipoff_ts"]
    ev_id = item["ev_id"]

    cutoff_ts = tipoff_ts - int(tipoff_freeze_seconds)
    poly_slug = f"nba-{away_team.lower()}-{home_team.lower()}-{date_iso}"

    try:
        gamma = fetch_fn(
            f"https://gamma-api.polymarket.com/events?slug={urllib.parse.quote(poly_slug)}"
        )
    except Exception as exc:
        return None, {"poly_slug": poly_slug, "reason": f"gamma_error:{exc}"}
    if not isinstance(gamma, list) or not gamma:
        return None, {"poly_slug": poly_slug, "reason": "missing_polymarket_event"}
    poly_winner, poly_closed_ms = parse_polymarket_gamma_resolution(gamma[0])
    if poly_winner is None:
        return None, {"poly_slug": poly_slug, "reason": "polymarket_not_resolved"}
    if poly_winner != espn_winner:
        return None, {
            "poly_slug": poly_slug,
            "reason": f"winner_mismatch:espn={espn_winner}!=poly={poly_winner}",
        }
    mkt_meta = _extract_poly_moneyline_market(gamma[0], away_team, home_team)
    if not mkt_meta or not mkt_meta["away_token_id"]:
        return None, {"poly_slug": poly_slug, "reason": "missing_moneyline_tokens"}

    try:
        poly_snap = _fetch_poly_pre_tipoff_price_snapshot(
            mkt_meta["away_token_id"],
            cutoff_ts,
            fetch_fn=fetch_fn,
        )
    except Exception as exc:
        return None, {"poly_slug": poly_slug, "reason": f"poly_history_error:{exc}"}
    if poly_snap is None:
        return None, {"poly_slug": poly_slug, "reason": "no_pre_tipoff_poly_history"}

    kalshi_snap = _fetch_kalshi_pre_tipoff_snapshot(
        date_iso, away_team, home_team, cutoff_ts, fetch_fn=fetch_fn
    )
    if kalshi_snap is not None:
        kw = kalshi_snap.get("kalshi_winner")
        if kw is not None and kw != espn_winner:
            return None, {
                "poly_slug": poly_slug,
                "reason": f"kalshi_winner_mismatch:espn={espn_winner}!=kalshi={kw}",
            }

    espn_closing_away_prob: float | None = None
    try:
        summ = fetch_fn(
            "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary"
            f"?event={ev_id}"
        )
        pickcenter = summ.get("pickcenter") or []
        if pickcenter:
            pc = pickcenter[0]
            away_ml = (pc.get("awayTeamOdds") or {}).get("moneyLine")
            home_ml = (pc.get("homeTeamOdds") or {}).get("moneyLine")
            if away_ml is not None and home_ml is not None:
                devigged = devig_two_way_moneylines(float(away_ml), float(home_ml))
                if devigged is not None:
                    espn_closing_away_prob = round(devigged[0], 6)
    except Exception:
        pass

    record = {
        "schema_version": "monday.nba_historical_game.v1",
        "data_fidelity": TRADE_ONLY_FIDELITY,
        "date_iso": date_iso,
        "poly_slug": poly_slug,
        "away_team": away_team,
        "home_team": home_team,
        "tipoff_utc_s": tipoff_ts,
        "pit_cutoff_utc_s": cutoff_ts,
        "settled_utc_ms": poly_closed_ms,
        "away_score": away_score,
        "home_score": home_score,
        "winner_team": espn_winner,
        "poly_final_volume_usd_non_pit": round(mkt_meta["volume_usd"], 2),
        **poly_snap,
        "kalshi_event_ticker": (
            kalshi_snap["kalshi_event_ticker"] if kalshi_snap else None
        ),
        "kalshi_candle_end_ts": (
            kalshi_snap["kalshi_candle_end_ts"] if kalshi_snap else None
        ),
        "kalshi_away_bid": kalshi_snap["kalshi_away_bid"] if kalshi_snap else None,
        "kalshi_away_ask": kalshi_snap["kalshi_away_ask"] if kalshi_snap else None,
        "kalshi_away_mid": kalshi_snap["kalshi_away_mid"] if kalshi_snap else None,
        "espn_closing_away_prob_non_pit": espn_closing_away_prob,
    }
    return record, None


def fetch_historical_nba_dataset(
    start_date: str,
    end_date: str,
    out_path: Path,
    *,
    tipoff_freeze_seconds: int = 180,
    max_workers: int = 6,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Fetch real finalized NBA games with strict PIT pre-tipoff Polymarket + Kalshi data."""
    records: list[dict[str, Any]] = []
    excluded: list[dict[str, Any]] = []
    game_items: list[dict[str, Any]] = []

    for date_iso in _iter_dates(start_date, end_date):
        compact = date_iso.replace("-", "")
        sb_url = (
            "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard"
            f"?dates={compact}"
        )
        scoreboard = fetch_fn(sb_url)
        for ev in scoreboard.get("events") or []:
            comps = ev.get("competitions") or []
            if not comps:
                continue
            comp = comps[0]
            st_type = (comp.get("status") or {}).get("type") or {}
            if not st_type.get("completed") or st_type.get("state") != "post":
                continue

            away_c = next(
                (c for c in comp.get("competitors") or [] if c.get("homeAway") == "away"),
                None,
            )
            home_c = next(
                (c for c in comp.get("competitors") or [] if c.get("homeAway") == "home"),
                None,
            )
            if not away_c or not home_c:
                continue
            away_team = normalize_espn_team_abbr(
                str((away_c.get("team") or {}).get("abbreviation", ""))
            )
            home_team = normalize_espn_team_abbr(
                str((home_c.get("team") or {}).get("abbreviation", ""))
            )
            try:
                away_score = int(away_c.get("score"))
                home_score = int(home_c.get("score"))
            except (TypeError, ValueError):
                continue
            if away_score == home_score:
                continue
            espn_winner = away_team if away_score > home_score else home_team
            tipoff_ts = _parse_iso_to_utc_s(comp.get("date") or ev.get("date"))
            if tipoff_ts is None:
                excluded.append(
                    {
                        "date_iso": date_iso,
                        "matchup": f"{away_team}@{home_team}",
                        "reason": "missing_tipoff_ts",
                    }
                )
                continue
            game_items.append(
                {
                    "date_iso": date_iso,
                    "away_team": away_team,
                    "home_team": home_team,
                    "away_score": away_score,
                    "home_score": home_score,
                    "espn_winner": espn_winner,
                    "tipoff_ts": tipoff_ts,
                    "ev_id": str(ev["id"]),
                }
            )

    workers = max(1, min(int(max_workers), len(game_items) or 1))
    if workers == 1:
        results = [
            _process_single_historical_game(
                item, tipoff_freeze_seconds=tipoff_freeze_seconds, fetch_fn=fetch_fn
            )
            for item in game_items
        ]
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [
                pool.submit(
                    _process_single_historical_game,
                    item,
                    tipoff_freeze_seconds=tipoff_freeze_seconds,
                    fetch_fn=fetch_fn,
                )
                for item in game_items
            ]
            results = [f.result() for f in futs]

    for rec, exc_item in results:
        if rec is not None:
            records.append(rec)
        elif exc_item is not None:
            excluded.append(exc_item)

    records.sort(key=lambda r: (r["tipoff_utc_s"], r["poly_slug"]))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_path.with_suffix(out_path.suffix + ".tmp")
    with tmp.open("w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec, sort_keys=True) + "\n")
    tmp.replace(out_path)

    manifest = {
        "schema_version": "monday.nba_historical_manifest.v1",
        "data_fidelity": TRADE_ONLY_FIDELITY,
        "start_date": start_date,
        "end_date": end_date,
        "tipoff_freeze_seconds": tipoff_freeze_seconds,
        "game_count": len(records),
        "excluded_count": len(excluded),
        "excluded_samples": excluded[:20],
        "dataset_path": str(out_path),
        "dataset_sha256": sha256_jcs_value(records),
    }
    return manifest


def _eval_forecast_slice(
    rows: list[dict[str, Any]], spec: NbaBacktestSpec
) -> dict[str, Any]:
    buckets: dict[str, list[tuple[float, float]]] = {
        "poly_last_trade_pit": [],
        "kalshi_mid_pit": [],
        "fair_prob_l2_pit_kalshi_only": [],
        "espn_closing_sb_non_pit": [],
        "fair_prob_l2_with_closing_sb_non_pit": [],
    }
    for r in rows:
        y_away = 1.0 if r["winner_team"] == r["away_team"] else 0.0
        p_poly = r.get("poly_away_last_trade")
        p_kalshi = r.get("kalshi_away_mid")
        p_sb = r.get("espn_closing_away_prob_non_pit")
        if is_valid_prob(p_poly):
            buckets["poly_last_trade_pit"].append((float(p_poly), y_away))
        if is_valid_prob(p_kalshi):
            buckets["kalshi_mid_pit"].append((float(p_kalshi), y_away))
        if is_valid_prob(p_poly) and is_valid_prob(p_kalshi):
            fair_pit = compute_fair_prob_l2(
                float(p_poly), kalshi_mid=float(p_kalshi), spec=spec
            )
            buckets["fair_prob_l2_pit_kalshi_only"].append((fair_pit, y_away))
        if is_valid_prob(p_sb):
            buckets["espn_closing_sb_non_pit"].append((float(p_sb), y_away))
        if is_valid_prob(p_poly) and (is_valid_prob(p_kalshi) or is_valid_prob(p_sb)):
            fair_diag = compute_fair_prob_l2(
                float(p_poly),
                kalshi_mid=float(p_kalshi) if is_valid_prob(p_kalshi) else None,
                sportsbook_prob=float(p_sb) if is_valid_prob(p_sb) else None,
                spec=spec,
            )
            buckets["fair_prob_l2_with_closing_sb_non_pit"].append((fair_diag, y_away))

    out: dict[str, Any] = {"games": len(rows), "models": {}}
    for name, pairs in buckets.items():
        if not pairs:
            out["models"][name] = {"n": 0, "brier": None, "log_loss": None}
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
        out["models"][name] = {
            "n": len(pairs),
            "brier": round(brier, 6),
            "log_loss": round(ll, 6),
        }

    # Compute paired Brier skill on the exact subset where both Poly and Kalshi exist.
    paired_poly: list[tuple[float, float]] = []
    paired_l2: list[tuple[float, float]] = []
    for r in rows:
        y_away = 1.0 if r["winner_team"] == r["away_team"] else 0.0
        p_poly = r.get("poly_away_last_trade")
        p_kalshi = r.get("kalshi_away_mid")
        if is_valid_prob(p_poly) and is_valid_prob(p_kalshi):
            paired_poly.append((float(p_poly), y_away))
            paired_l2.append(
                (compute_fair_prob_l2(float(p_poly), kalshi_mid=float(p_kalshi), spec=spec), y_away)
            )
    if paired_poly:
        b_p = sum((p - y) ** 2 for p, y in paired_poly) / len(paired_poly)
        b_m = sum((p - y) ** 2 for p, y in paired_l2) / len(paired_l2)
        out["paired_pit_kalshi_n"] = len(paired_poly)
        out["paired_poly_brier"] = round(b_p, 6)
        out["paired_l2_brier"] = round(b_m, 6)
        out["paired_brier_skill_vs_poly"] = round(1.0 - (b_m / b_p), 6) if b_p > 0 else None
    else:
        out["paired_pit_kalshi_n"] = 0
        out["paired_brier_skill_vs_poly"] = None
    return out


def _simulate_taker_arm(
    rows: list[dict[str, Any]],
    *,
    spec: NbaBacktestSpec,
    slippage_bps: int,
    use_l2_shrinkage: bool,
) -> dict[str, Any]:
    """Conservative taker-only trade-price diagnostic using strict PIT Kalshi anchor."""
    slip_prob = slippage_bps / 10_000.0
    trades: list[dict[str, Any]] = []

    for r in rows:
        p_poly_away = r.get("poly_away_last_trade")
        p_kalshi_away = r.get("kalshi_away_mid")
        if not (is_valid_prob(p_poly_away) and is_valid_prob(p_kalshi_away)):
            continue
        # Do not filter strict-PIT decisions using post-game cumulative Gamma volume.
        # Only PIT pre-tipoff observations (`poly_pre_tipoff_point_count` when present) may gate eligibility.
        if r.get("poly_pre_tipoff_point_count") is not None and int(
            r["poly_pre_tipoff_point_count"]
        ) < 1:
            continue

        candidates: list[tuple[float, dict[str, Any]]] = []
        for team, p_poly, p_kalshi in (
            (r["away_team"], float(p_poly_away), float(p_kalshi_away)),
            (r["home_team"], 1.0 - float(p_poly_away), 1.0 - float(p_kalshi_away)),
        ):
            entry_ask = min(0.99, p_poly + slip_prob)
            if not is_valid_prob(entry_ask):
                continue
            v2_fee = polymarket_v2_taker_fee_per_share(
                entry_ask, spec.poly_taker_fee_rate, spec.poly_taker_fee_exponent
            )
            eff_cost = entry_ask + v2_fee
            fair_p = (
                compute_fair_prob_l2(p_poly, kalshi_mid=p_kalshi, spec=spec)
                if use_l2_shrinkage
                else p_kalshi
            )
            net_edge = fair_p - eff_cost
            if net_edge >= spec.min_net_taker_edge_prob and p_kalshi >= eff_cost + 0.005:
                notional = compute_fractional_kelly_usd(fair_p, eff_cost, spec)
                if notional >= 10.0:
                    candidates.append(
                        (
                            net_edge,
                            {
                                "poly_slug": r["poly_slug"],
                                "date_iso": r["date_iso"],
                                "settled_utc_ms": r.get("settled_utc_ms"),
                                "team": team,
                                "won": (team == r["winner_team"]),
                                "entry_ask": round(entry_ask, 6),
                                "v2_fee": round(v2_fee, 6),
                                "fair_prob": round(fair_p, 6),
                                "kalshi_prob": round(p_kalshi, 6),
                                "net_edge": round(net_edge, 6),
                                "notional_usd": notional,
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

    # Compute realized max drawdown strictly by verified settlement order (`settled_utc_ms`).
    # Refuse to fabricate drawdown from tipoff order when any traded game lacks `settled_utc_ms`.
    if not trades:
        max_dd_pct: float | None = 0.0
        drawdown_basis = "settled_utc_ms"
    elif all(t.get("settled_utc_ms") is not None for t in trades):
        ordered = sorted(trades, key=lambda t: (int(t["settled_utc_ms"]), str(t["poly_slug"])))
        nav = spec.reference_capital_usd
        peak_nav = nav
        max_dd = 0.0
        for t in ordered:
            nav += float(t["pnl_usd"])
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
    return {
        "arm": "l2_shrinkage_taker" if use_l2_shrinkage else "unguided_raw_kalshi_control",
        "slippage_bps": slippage_bps,
        "trades": len(trades),
        "wins": wins,
        "win_rate": round(wins / len(trades), 4) if trades else None,
        "total_notional_usd": total_notional,
        "total_fees_usd": total_fees,
        "total_pnl_usd": total_pnl,
        "roi_on_notional_pct": (
            round((total_pnl / total_notional) * 100.0, 4) if total_notional > 0 else None
        ),
        "return_on_capital_pct": round((total_pnl / spec.reference_capital_usd) * 100.0, 4),
        "max_drawdown_pct": max_dd_pct,
        "drawdown_basis": drawdown_basis,
    }


def run_historical_trade_only_backtest(
    dataset_path: Path,
    *,
    spec: NbaBacktestSpec | None = None,
    slippage_bps_list: tuple[int, ...] = (50, 100, 150),
) -> dict[str, Any]:
    """Run strict-PIT chronological trade-only backtest with control arm and slippage stress."""
    cfg = spec or NbaBacktestSpec()
    cfg.validate()
    if not dataset_path.is_file():
        raise FileNotFoundError(f"Missing historical dataset: {dataset_path}")

    rows: list[dict[str, Any]] = []
    pit_violations = 0
    with dataset_path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            rec = json.loads(stripped)
            tipoff_ts = int(rec["tipoff_utc_s"])
            cutoff_ts = tipoff_ts - cfg.tipoff_freeze_seconds
            if int(rec["poly_trade_ts"]) > cutoff_ts:
                pit_violations += 1
                raise ValueError(
                    f"PIT violation at line {line_no} ({rec.get('poly_slug')}): "
                    f"poly_trade_ts={rec['poly_trade_ts']} > cutoff={cutoff_ts}"
                )
            k_mid = rec.get("kalshi_away_mid")
            k_ts = rec.get("kalshi_candle_end_ts")
            if is_valid_prob(k_mid):
                if k_ts is None:
                    pit_violations += 1
                    raise ValueError(
                        f"PIT violation at line {line_no} ({rec.get('poly_slug')}): "
                        "kalshi_away_mid present without kalshi_candle_end_ts"
                    )
                if int(k_ts) > cutoff_ts:
                    pit_violations += 1
                    raise ValueError(
                        f"PIT violation at line {line_no} ({rec.get('poly_slug')}): "
                        f"kalshi_candle_end_ts={k_ts} > cutoff={cutoff_ts}"
                    )
            elif k_ts is not None and int(k_ts) > cutoff_ts:
                pit_violations += 1
                raise ValueError(
                    f"PIT violation at line {line_no} ({rec.get('poly_slug')}): "
                    f"kalshi_candle_end_ts={k_ts} > cutoff={cutoff_ts}"
                )
            rows.append(rec)

    if not rows:
        raise ValueError(f"Historical dataset is empty: {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), str(r["poly_slug"])))
    split_idx = len(rows) // 2
    early_rows = rows[:split_idx]
    late_oos_rows = rows[split_idx:]

    stress_results: list[dict[str, Any]] = []
    for slip_bps in slippage_bps_list:
        stress_results.append(
            _simulate_taker_arm(rows, spec=cfg, slippage_bps=slip_bps, use_l2_shrinkage=True)
        )
        stress_results.append(
            _simulate_taker_arm(rows, spec=cfg, slippage_bps=slip_bps, use_l2_shrinkage=False)
        )

    report = {
        "schema_version": "monday.nba_historical_backtest_report.v1",
        "execution_mode": cfg.execution_mode,
        "data_fidelity": TRADE_ONLY_FIDELITY,
        "maker_backtest_supported": False,
        "maker_unsupported_reason": (
            "Historical Polymarket Data API v2 provides trades only, not historical L2 depth "
            "or queue position; use recorded `snapshots.jsonl` + `settle` for Maker replay."
        ),
        "dataset_path": str(dataset_path),
        "dataset_sha256": sha256_jcs_value(rows),
        "spec_sha256": cfg.sha256(),
        "pit_violations": pit_violations,
        "date_range": [rows[0]["date_iso"], rows[-1]["date_iso"]],
        "total_games": len(rows),
        "forecast_full": _eval_forecast_slice(rows, cfg),
        "forecast_chronological_split": {
            "early_half": _eval_forecast_slice(early_rows, cfg),
            "late_oos_half": _eval_forecast_slice(late_oos_rows, cfg),
        },
        "taker_stress_pit_kalshi_only": stress_results,
    }
    report["report_sha256"] = sha256_jcs_value(report)
    return report
