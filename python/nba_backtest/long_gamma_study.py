"""Strict-PIT NBA In-Play Long-Gamma (Volatility Capture & Score-Margin Strangle) Study.

SHADOW_ONLY_ZERO_REAL_MONEY — read-only research, offline L2 replay, and live strangle scanner.

Implements and rigorously tests TWO mathematically real Long-Gamma / Convexity mechanisms on
Polymarket NBA markets (never conflating single-binary YES+NO cash parity with real gamma):

  1. Dynamic Binary Volatility Harvesting (`replay_l2_tape_long_gamma`):
     - Verifies RFC-8785 JCS SHA-256 hash chain of recorded `monday.nba_l2_inplay_tape.v1` tapes.
     - Measures realized in-play probability path length (`sum |dp|`), convexity ratio
       (`path_len / net_move`), and zig-zag swing counts at 5pp / 8pp / 12pp.
     - Simulates strict-PIT 0-fee Maker volatility brackets entered during verified dead-ball
       windows in high-convexity games (`mid in [0.25, 0.75]`), requiring strict-through L2
       opposing depth >= `clip_shares` for BOTH entry and Maker take-profit exits, and pricing
       stop-loss / terminal exits by walking real recorded bid L2 VWAP minus V2 sports taker fees.

  2. Structural Score-Margin Long-Gamma Strangle (`scan_live_nba_strangle_long_gamma`):
     - Pairs Polymarket NBA Underdog Moneyline (`margin <= -1`) with Favorite Alt-Spread
       (`Favorite -K.5`, `margin >= K + 1`) on real CLOB L2 orderbooks.
     - Payoff is `$1.00` unless Favorite wins inside the narrow pin corridor `{1 .. K}`.
     - Mathematically Long Volatility (`dEV / d_sigma_pts > 0`): computes exact L2 Taker &
       0-fee Maker strangle costs, implied pin probability, analytical pin probability across
       NBA scoring dispersion regimes (`sigma_pts in {12.5, 14.0, 15.5}`), and the exact
       `breakeven_sigma_pts` required for positive Long-Gamma EV.
"""

from __future__ import annotations

import json
import math
import re
import urllib.parse
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .settlement import fetch_json_https
from .spec import (
    EXECUTION_MODE,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

LONG_GAMMA_REPLAY_SCHEMA = "monday.nba_long_gamma_l2_replay.v1"
LONG_GAMMA_STRANGLE_SCHEMA = "monday.nba_long_gamma_strangle_scan.v1"
NBA_L2_TAPE_SCHEMA = "monday.nba_l2_inplay_tape.v1"
GAMMA_API_BASE = "https://gamma-api.polymarket.com"
CLOB_API_BASE = "https://clob.polymarket.com"
POLYMARKET_SPORTS_V2_FEE_RATE = 0.030

SPREAD_LINE_RE = re.compile(r"Spread:\s*(.+?)\s*\(\s*([-+]?[0-9]+(?:\.[0-9]+)?)\s*\)", re.IGNORECASE)


def _norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def _norm_ppf(p: float) -> float:
    """Acklam-style / bisection inverse standard normal CDF (pure stdlib, 1e-10 accuracy)."""
    p_clamped = min(max(float(p), 1e-9), 1.0 - 1e-9)
    lo, hi = -8.0, 8.0
    for _ in range(64):
        mid = 0.5 * (lo + hi)
        if _norm_cdf(mid) < p_clamped:
            lo = mid
        else:
            hi = mid
    return 0.5 * (lo + hi)


def analytical_pin_corridor_prob(
    fav_win_prob: float,
    spread_line_abs: float,
    sigma_pts: float = 14.0,
    main_spread_mu: float | None = None,
) -> float:
    """Probability that the favorite wins by strictly between 1 and floor(spread_line_abs) points.

    Uses continuous normal score-margin model `M ~ N(mu, sigma_pts^2)`. When `main_spread_mu`
    (the market's 50% median spread line) is provided, pins `mu = main_spread_mu`; otherwise
    calibrates `mu = sigma_pts * Phi^{-1}(fav_win_prob)` so `P(M > 0) = fav_win_prob`.
    """
    if not (0.0 < fav_win_prob < 1.0 and spread_line_abs > 0.0 and sigma_pts > 0.0):
        return 0.0
    mu = float(main_spread_mu) if (main_spread_mu is not None and math.isfinite(main_spread_mu) and main_spread_mu >= 0.0) else (_norm_ppf(fav_win_prob) * sigma_pts)
    p_below_spread = _norm_cdf((spread_line_abs - mu) / sigma_pts)
    p_below_zero = _norm_cdf((0.0 - mu) / sigma_pts)
    return max(0.0, min(1.0, p_below_spread - p_below_zero))


def estimate_market_implied_sigma_pts(
    fav_win_prob: float,
    main_spread_abs: float | None,
) -> float | None:
    """Invert NBA market-implied scoring dispersion (Black-Scholes-style IV): `sigma = mu / Phi^{-1}(p)`."""
    if main_spread_abs is None or not (0.505 < fav_win_prob < 0.99 and main_spread_abs > 0.0):
        return None
    z0 = _norm_ppf(fav_win_prob)
    if z0 <= 1e-4:
        return None
    return round(float(main_spread_abs) / z0, 2)


def solve_breakeven_sigma_pts(
    fav_win_prob: float,
    spread_line_abs: float,
    strangle_cost: float,
    main_spread_mu: float | None = None,
) -> float | None:
    """Solve minimum `sigma_pts` where `1 - P_pin(sigma) >= strangle_cost` (positive Long-Gamma EV)."""
    target_pin = 1.0 - float(strangle_cost)
    if target_pin <= 0.0:
        return None
    if target_pin >= 1.0:
        return 0.0
    # P_pin(sigma) is strictly decreasing in sigma_pts for fixed mu and spread_line_abs > 0
    if analytical_pin_corridor_prob(fav_win_prob, spread_line_abs, 4.0, main_spread_mu=main_spread_mu) <= target_pin:
        return 4.0
    if analytical_pin_corridor_prob(fav_win_prob, spread_line_abs, 60.0, main_spread_mu=main_spread_mu) > target_pin:
        return None
    lo, hi = 4.0, 60.0
    for _ in range(48):
        mid = 0.5 * (lo + hi)
        if analytical_pin_corridor_prob(fav_win_prob, spread_line_abs, mid, main_spread_mu=main_spread_mu) > target_pin:
            lo = mid
        else:
            hi = mid
    return round(hi, 2)


def _walk_l2_for_shares(levels: list[tuple[float, float]], target_shares: float) -> dict[str, Any]:
    if target_shares <= 0.0 or not levels:
        return {"fillable": False, "vwap": None, "filled_shares": 0.0, "levels_consumed": 0}
    rem = float(target_shares)
    cost = 0.0
    filled = 0.0
    lvls = 0
    for px, sz in levels:
        if not (math.isfinite(px) and math.isfinite(sz) and 0.0 < px < 1.0 and sz > 0.0):
            continue
        take = min(rem, sz)
        cost += take * px
        filled += take
        rem -= take
        lvls += 1
        if rem <= 1e-9:
            break
    return {
        "fillable": rem <= 1e-6 and filled > 0.0,
        "vwap": round(cost / filled, 6) if filled > 0.0 else None,
        "filled_shares": round(filled, 6),
        "levels_consumed": lvls,
    }


def _opposing_depth(levels: list[tuple[float, float]], side: str, limit_px: float) -> float:
    total = 0.0
    for px, sz in levels:
        if not (math.isfinite(px) and math.isfinite(sz) and sz > 0.0):
            continue
        if side == "buy" and px <= limit_px + 1e-9:
            total += sz
        elif side == "sell" and px >= limit_px - 1e-9:
            total += sz
    return total


def _count_zigzag_swings(values: list[float], threshold: float) -> int:
    if len(values) < 2 or threshold <= 0.0:
        return 0
    swings = 0
    extreme = values[0]
    direction = 0
    for v in values[1:]:
        if direction == 0:
            if v >= extreme + threshold:
                direction = 1
                extreme = v
                swings += 1
            elif v <= extreme - threshold:
                direction = -1
                extreme = v
                swings += 1
        elif direction == 1:
            if v > extreme:
                extreme = v
            elif v <= extreme - threshold:
                direction = -1
                extreme = v
                swings += 1
        else:
            if v < extreme:
                extreme = v
            elif v >= extreme + threshold:
                direction = 1
                extreme = v
                swings += 1
    return swings


def load_verified_nba_l2_tape(tape_path: str | Path) -> list[dict[str, Any]]:
    """Load and fail-closed verify RFC-8785 JCS SHA-256 hash chain of `monday.nba_l2_inplay_tape.v1`."""
    p = Path(tape_path)
    if not p.exists():
        raise FileNotFoundError(f"NBA L2 tape not found: {p}")
    frames: list[dict[str, Any]] = []
    expected_prev = "0" * 64
    prev_ts = -1
    with p.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            ln = raw.strip()
            if not ln:
                continue
            rec = json.loads(ln)
            if rec.get("schema_version") != NBA_L2_TAPE_SCHEMA:
                raise ValueError(f"Line {line_no}: unexpected schema_version={rec.get('schema_version')}")
            if rec.get("execution_mode") != EXECUTION_MODE:
                raise ValueError(f"Line {line_no}: refusing non-shadow mode={rec.get('execution_mode')}")
            recorded_hash = rec.get("frame_sha256")
            if not isinstance(recorded_hash, str) or len(recorded_hash) != 64:
                raise ValueError(f"Line {line_no}: invalid frame_sha256")
            if rec.get("prev_frame_sha256") != expected_prev:
                raise ValueError(f"Line {line_no}: prev_frame_sha256 chain break")
            body = {k: v for k, v in rec.items() if k != "frame_sha256"}
            recomputed = sha256_jcs_value(body)
            if recomputed != recorded_hash:
                raise ValueError(
                    f"Line {line_no}: RFC-8785 SHA-256 mismatch (expected {recomputed[:12]}, got {recorded_hash[:12]})"
                )
            ts = int(rec.get("captured_utc_ms") or 0)
            if ts < prev_ts:
                raise ValueError(f"Line {line_no}: non-monotonic captured_utc_ms")
            prev_ts = ts
            expected_prev = recorded_hash
            frames.append(rec)
    return frames


@dataclass(frozen=True)
class GammaBracketSpec:
    tp_bps: int = 800
    sl_bps: int | None = 1200
    dip_entry_offset_bps: int = 0  # 0 = join best_bid; >0 = rest below mid to catch run dips
    clip_shares: float = 25.0
    min_entry_mid: float = 0.25
    max_entry_mid: float = 0.75
    entry_phases: tuple[str, ...] = ("in_play_dead_ball_intermission",)
    quote_ttl_secs: float = 900.0
    fee_rate: float = POLYMARKET_SPORTS_V2_FEE_RATE


def _parse_book_levels(raw_levels: list[dict[str, Any]] | None, *, reverse: bool) -> list[tuple[float, float]]:
    out = []
    for lvl in raw_levels or []:
        if not isinstance(lvl, dict):
            continue
        px = lvl.get("price")
        sz = lvl.get("size_shares")
        if isinstance(px, (int, float)) and isinstance(sz, (int, float)) and 0.0 < px < 1.0 and sz > 0.0:
            out.append((float(px), float(sz)))
    out.sort(key=lambda x: x[0], reverse=reverse)
    return out


def _simulate_gamma_bracket_on_series(
    game_series: dict[str, list[dict[str, Any]]],
    spec: GammaBracketSpec,
) -> dict[str, Any]:
    """Strictly causal L2 Long-Gamma volatility-harvesting bracket replay across recorded NBA games."""
    tp_prob = spec.tp_bps / 10_000.0
    sl_prob = (spec.sl_bps / 10_000.0) if spec.sl_bps is not None else None
    dip_offset = spec.dip_entry_offset_bps / 10_000.0
    ttl_ms = int(round(spec.quote_ttl_secs * 1000.0))

    quotes_posted = 0
    entries_filled = 0
    tp_harvests = 0
    sl_exits = 0
    terminal_exits = 0
    total_pnl_bps = 0.0
    hold_control_pnl_bps = 0.0
    trades: list[dict[str, Any]] = []

    for slug, pts in sorted(game_series.items()):
        inplay_pts = [
            p for p in pts
            if p["phase"] in ("in_play_live_active", "in_play_dead_ball_intermission")
        ]
        if len(inplay_pts) < 2:
            continue

        resting_entry: dict[str, Any] | None = None
        open_pos: dict[str, Any] | None = None

        for p in inplay_pts:
            ts = p["ts"]
            bb = p["best_bid"]
            ba = p["best_ask"]
            mid = p["mid"]
            bids = p["bids"]
            asks = p["asks"]
            phase = p["phase"]

            # 1. Manage open position: check 0-fee Maker TP harvest first, then SL taker exit
            if open_pos is not None:
                tp_px = open_pos["tp_px"]
                if bb >= tp_px - 1e-9 and _opposing_depth(bids, "sell", tp_px) >= spec.clip_shares - 1e-9:
                    pnl_bps = (tp_px - open_pos["entry_px"]) * 10_000.0
                    total_pnl_bps += pnl_bps
                    tp_harvests += 1
                    trades.append({
                        "slug": slug,
                        "entry_px": open_pos["entry_px"],
                        "exit_px": tp_px,
                        "exit_reason": "maker_tp_harvest",
                        "pnl_bps": round(pnl_bps, 2),
                        "hold_secs": round((ts - open_pos["entry_ts"]) / 1000.0, 1),
                    })
                    open_pos = None
                    continue
                if sl_prob is not None and bb <= (open_pos["entry_px"] - sl_prob + 1e-9):
                    exit_walk = _walk_l2_for_shares(bids, spec.clip_shares)
                    exit_px = exit_walk["vwap"] if exit_walk["fillable"] and exit_walk["vwap"] is not None else bb
                    fee_prob = polymarket_v2_taker_fee_per_share(exit_px, spec.fee_rate, 1.0)
                    pnl_bps = (exit_px - open_pos["entry_px"] - fee_prob) * 10_000.0
                    total_pnl_bps += pnl_bps
                    sl_exits += 1
                    trades.append({
                        "slug": slug,
                        "entry_px": open_pos["entry_px"],
                        "exit_px": exit_px,
                        "exit_reason": "taker_stop_loss",
                        "pnl_bps": round(pnl_bps, 2),
                        "hold_secs": round((ts - open_pos["entry_ts"]) / 1000.0, 1),
                    })
                    open_pos = None
                    continue
                continue

            # 2. Check resting entry quote for strict-through fill (>= clip_shares opposing ask depth)
            if resting_entry is not None:
                if ts > resting_entry["posted_ts"] + ttl_ms:
                    resting_entry = None
                elif ts > resting_entry["posted_ts"]:
                    q_px = resting_entry["quote_px"]
                    if ba <= q_px + 1e-9 and _opposing_depth(asks, "buy", q_px) >= spec.clip_shares - 1e-9:
                        entries_filled += 1
                        open_pos = {
                            "entry_px": q_px,
                            "entry_ts": ts,
                            "tp_px": min(0.99, round(q_px + tp_prob, 4)),
                        }
                        # Also record buy-and-hold control baseline from same fill price to last observed frame
                        last_p = inplay_pts[-1]
                        last_walk = _walk_l2_for_shares(last_p["bids"], spec.clip_shares)
                        last_exit_px = last_walk["vwap"] if last_walk["fillable"] and last_walk["vwap"] is not None else last_p["best_bid"]
                        last_fee = polymarket_v2_taker_fee_per_share(last_exit_px, spec.fee_rate, 1.0)
                        hold_control_pnl_bps += (last_exit_px - q_px - last_fee) * 10_000.0
                        resting_entry = None
                        continue

            # 3. Arm new passive 0-fee Maker entry in eligible phase & convexity band
            if resting_entry is None and open_pos is None and phase in spec.entry_phases:
                if spec.min_entry_mid <= mid <= spec.max_entry_mid:
                    target_px = round(max(0.02, min(bb, mid - dip_offset)), 2)
                    if target_px < ba - 1e-6:
                        resting_entry = {"quote_px": target_px, "posted_ts": ts}
                        quotes_posted += 1

        # Terminal liquidation of any still-open position at end of game tape
        if open_pos is not None:
            last_p = inplay_pts[-1]
            exit_walk = _walk_l2_for_shares(last_p["bids"], spec.clip_shares)
            exit_px = exit_walk["vwap"] if exit_walk["fillable"] and exit_walk["vwap"] is not None else last_p["best_bid"]
            fee_prob = polymarket_v2_taker_fee_per_share(exit_px, spec.fee_rate, 1.0)
            pnl_bps = (exit_px - open_pos["entry_px"] - fee_prob) * 10_000.0
            total_pnl_bps += pnl_bps
            terminal_exits += 1
            trades.append({
                "slug": slug,
                "entry_px": open_pos["entry_px"],
                "exit_px": exit_px,
                "exit_reason": "terminal_mark_to_bid_net_fee",
                "pnl_bps": round(pnl_bps, 2),
                "hold_secs": round((last_p["ts"] - open_pos["entry_ts"]) / 1000.0, 1),
            })

    mean_pnl_bps = round(total_pnl_bps / entries_filled, 2) if entries_filled > 0 else None
    mean_hold_bps = round(hold_control_pnl_bps / entries_filled, 2) if entries_filled > 0 else None
    if entries_filled < 15:
        verdict = "INSUFFICIENT_SAMPLES"
    elif mean_pnl_bps is not None and mean_pnl_bps > 0.0 and (mean_hold_bps is None or mean_pnl_bps > mean_hold_bps):
        verdict = "SHADOW_CANDIDATE_POSITIVE_GAMMA_HARVEST"
    else:
        verdict = "NO_PROMOTION_NEGATIVE_OR_UNDERPERFORMS_HOLD"

    return {
        "tp_bps": spec.tp_bps,
        "sl_bps": spec.sl_bps,
        "dip_entry_offset_bps": spec.dip_entry_offset_bps,
        "entry_phases": list(spec.entry_phases),
        "executable": False,
        "verdict": verdict,
        "quotes_posted": quotes_posted,
        "entries_filled": entries_filled,
        "fill_rate": round(entries_filled / quotes_posted, 4) if quotes_posted > 0 else 0.0,
        "tp_harvests": tp_harvests,
        "sl_exits": sl_exits,
        "terminal_exits": terminal_exits,
        "total_pnl_bps": round(total_pnl_bps, 2),
        "mean_pnl_bps_per_fill": mean_pnl_bps,
        "buy_and_hold_control_mean_bps": mean_hold_bps,
        "gamma_alpha_vs_hold_bps": round(mean_pnl_bps - mean_hold_bps, 2) if (mean_pnl_bps is not None and mean_hold_bps is not None) else None,
        "sample_trades": trades[:10],
    }


def replay_l2_tape_long_gamma(
    tape_path: str | Path,
    *,
    clip_shares: float = 25.0,
    tp_grid_bps: tuple[int, ...] = (600, 800, 1200),
    sl_grid_bps: tuple[int | None, ...] = (None, 1200),
) -> dict[str, Any]:
    """Audit realized in-play probability volatility & Long-Gamma bracket harvesting on an NBA L2 tape."""
    frames = load_verified_nba_l2_tape(tape_path)
    game_series: dict[str, list[dict[str, Any]]] = defaultdict(list)

    for rec in frames:
        ts = int(rec["captured_utc_ms"])
        for g in rec.get("games") or []:
            slug = str(g.get("poly_slug") or "")
            aw = g.get("away_l2")
            if not slug or not isinstance(aw, dict) or aw.get("crossed"):
                continue
            bb = aw.get("best_bid")
            ba = aw.get("best_ask")
            mid = aw.get("mid_price")
            if not (isinstance(bb, (int, float)) and isinstance(ba, (int, float)) and isinstance(mid, (int, float)) and 0.0 < bb < ba < 1.0):
                continue
            game_series[slug].append({
                "ts": ts,
                "phase": str(g.get("phase") or "unknown"),
                "best_bid": float(bb),
                "best_ask": float(ba),
                "mid": float(mid),
                "spread_bps": float(aw.get("spread_bps") or round((ba - bb) * 10_000.0, 2)),
                "bids": _parse_book_levels(aw.get("bids"), reverse=True),
                "asks": _parse_book_levels(aw.get("asks"), reverse=False),
            })

    volatility_profiles = []
    for slug, pts in sorted(game_series.items()):
        inplay = [p for p in pts if p["phase"] in ("in_play_live_active", "in_play_dead_ball_intermission")]
        if len(inplay) < 2:
            continue
        mids = [p["mid"] for p in inplay]
        spreads = sorted(p["spread_bps"] for p in inplay)
        deadballs = [p for p in inplay if p["phase"] == "in_play_dead_ball_intermission"]
        path_len_pp = sum(abs(mids[i] - mids[i - 1]) for i in range(1, len(mids))) * 100.0
        net_move_pp = abs(mids[-1] - mids[0]) * 100.0
        volatility_profiles.append({
            "poly_slug": slug,
            "inplay_frames": len(inplay),
            "deadball_frames": len(deadballs),
            "mid_min": round(min(mids), 4),
            "mid_max": round(max(mids), 4),
            "span_pp": round((max(mids) - min(mids)) * 100.0, 2),
            "path_len_pp": round(path_len_pp, 2),
            "net_move_pp": round(net_move_pp, 2),
            "convexity_ratio": round(path_len_pp / max(net_move_pp, 1.0), 2),
            "swings_5pp": _count_zigzag_swings(mids, 0.05),
            "swings_8pp": _count_zigzag_swings(mids, 0.08),
            "swings_12pp": _count_zigzag_swings(mids, 0.12),
            "median_spread_bps": round(spreads[len(spreads) // 2], 1),
        })

    bracket_grid = []
    for entry_mode_label, entry_phases, dip_off in (
        ("deadball_at_bid", ("in_play_dead_ball_intermission",), 0),
        ("inplay_dip_500bp", ("in_play_dead_ball_intermission", "in_play_live_active"), 500),
    ):
        for tp in tp_grid_bps:
            for sl in sl_grid_bps:
                res = _simulate_gamma_bracket_on_series(
                    game_series,
                    GammaBracketSpec(
                        tp_bps=int(tp),
                        sl_bps=int(sl) if sl is not None else None,
                        dip_entry_offset_bps=dip_off,
                        clip_shares=clip_shares,
                        entry_phases=entry_phases,
                    ),
                )
                res["entry_mode"] = entry_mode_label
                bracket_grid.append(res)

    return {
        "schema_version": LONG_GAMMA_REPLAY_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "tape_path": str(tape_path),
        "verified_frame_count": len(frames),
        "inplay_games_count": len(volatility_profiles),
        "game_volatility_profiles": volatility_profiles,
        "bracket_grid": bracket_grid,
    }


def evaluate_nba_strangle_from_books(
    *,
    event_slug: str,
    underdog_team: str,
    favorite_team: str,
    underdog_ml_book: dict[str, Any],
    favorite_ml_mid: float,
    spread_line_abs: float,
    fav_spread_book: dict[str, Any],
    main_spread_abs: float | None = None,
    clip_shares: float = 25.0,
    fee_rate: float = POLYMARKET_SPORTS_V2_FEE_RATE,
) -> dict[str, Any]:
    """Evaluate one Moneyline + Alt-Spread Score-Margin Long-Gamma Strangle on real L2 books.

    Applies strict anti-spread-mirage capping (`maker_ev <= mid_ev`) so wide bid-ask spreads on
    illiquid extreme alt-spreads never fabricate fake Maker edge when midpoint EV is negative,
    and anchors `mu` to `main_spread_abs` when available to expose true market-implied volatility.
    """
    w_dog = _walk_l2_for_shares(underdog_ml_book["asks"], clip_shares)
    w_fav = _walk_l2_for_shares(fav_spread_book["asks"], clip_shares)
    taker_fillable = bool(w_dog["fillable"] and w_fav["fillable"])

    if taker_fillable and w_dog["vwap"] is not None and w_fav["vwap"] is not None:
        taker_fee = (
            polymarket_v2_taker_fee_per_share(w_dog["vwap"], fee_rate, 1.0)
            + polymarket_v2_taker_fee_per_share(w_fav["vwap"], fee_rate, 1.0)
        )
        taker_cost = round(w_dog["vwap"] + w_fav["vwap"] + taker_fee, 6)
        taker_implied_pin = round(max(0.0, 1.0 - taker_cost), 6)
    else:
        taker_fee = None
        taker_cost = None
        taker_implied_pin = None

    maker_cost = round(underdog_ml_book["best_bid"] + fav_spread_book["best_bid"], 6)
    maker_implied_pin = round(max(0.0, 1.0 - maker_cost), 6)
    mid_cost = round(underdog_ml_book["mid"] + fav_spread_book["mid"], 6)
    mid_implied_pin = round(max(0.0, 1.0 - mid_cost), 6)

    pin_s12p5 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 12.5, main_spread_mu=main_spread_abs)
    pin_s14 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 14.0, main_spread_mu=main_spread_abs)
    pin_s15p5 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 15.5, main_spread_mu=main_spread_abs)
    vega_per_pt_bps = round(((1.0 - pin_s15p5) - (1.0 - pin_s14)) / 1.5 * 10_000.0, 2)
    market_implied_sigma = estimate_market_implied_sigma_pts(favorite_ml_mid, main_spread_abs)

    mid_ev_s14_bps = round(((1.0 - pin_s14) - mid_cost) * 10_000.0, 2)
    mid_ev_s15p5_bps = round(((1.0 - pin_s15p5) - mid_cost) * 10_000.0, 2)
    # Anti-spread-mirage bound: conservative 0-fee Maker EV never exceeds structural midpoint EV
    raw_maker_ev_s14 = ((1.0 - pin_s14) - maker_cost) * 10_000.0
    raw_maker_ev_s15p5 = ((1.0 - pin_s15p5) - maker_cost) * 10_000.0
    maker_ev_s14_bps = round(min(mid_ev_s14_bps, raw_maker_ev_s14), 2)
    maker_ev_s15p5_bps = round(min(mid_ev_s15p5_bps, raw_maker_ev_s15p5), 2)
    taker_ev_s14_bps = round(((1.0 - pin_s14) - taker_cost) * 10_000.0, 2) if taker_cost is not None else None
    taker_ev_s15p5_bps = round(((1.0 - pin_s15p5) - taker_cost) * 10_000.0, 2) if taker_cost is not None else None

    be_sigma_mid = solve_breakeven_sigma_pts(favorite_ml_mid, spread_line_abs, mid_cost, main_spread_mu=main_spread_abs)
    be_sigma_taker = solve_breakeven_sigma_pts(favorite_ml_mid, spread_line_abs, taker_cost, main_spread_mu=main_spread_abs) if taker_cost is not None else None
    combined_spread_bps = round(((underdog_ml_book["best_ask"] - underdog_ml_book["best_bid"]) + (fav_spread_book["best_ask"] - fav_spread_book["best_bid"])) * 10_000.0, 1)

    if taker_ev_s14_bps is not None and taker_ev_s14_bps >= 50.0 and combined_spread_bps <= 300.0:
        verdict = "TAKER_LONG_GAMMA_CANDIDATE"
    elif maker_ev_s14_bps >= 100.0 and combined_spread_bps <= 300.0:
        verdict = "MAKER_LONG_GAMMA_CANDIDATE"
    elif maker_ev_s15p5_bps >= 100.0 and combined_spread_bps <= 300.0:
        verdict = "HIGH_PACE_REGIME_MAKER_CANDIDATE"
    else:
        verdict = "NO_TRADE_EFFICIENT_PIN"

    return {
        "event_slug": event_slug,
        "underdog_team": underdog_team,
        "favorite_team": favorite_team,
        "favorite_ml_mid": round(favorite_ml_mid, 4),
        "main_spread_abs": main_spread_abs,
        "market_implied_sigma_pts": market_implied_sigma,
        "spread_line_abs": spread_line_abs,
        "pin_corridor": f"{favorite_team} wins by 1..{int(math.floor(spread_line_abs))} pts",
        "clip_shares": clip_shares,
        "combined_spread_bps": combined_spread_bps,
        "underdog_ml_bid_ask": [underdog_ml_book["best_bid"], underdog_ml_book["best_ask"]],
        "fav_spread_bid_ask": [fav_spread_book["best_bid"], fav_spread_book["best_ask"]],
        "mid_strangle_cost": mid_cost,
        "mid_implied_pin_prob": mid_implied_pin,
        "maker_strangle_cost": maker_cost,
        "maker_implied_pin_prob": maker_implied_pin,
        "taker_fillable": taker_fillable,
        "taker_strangle_cost": taker_cost,
        "taker_implied_pin_prob": taker_implied_pin,
        "taker_v2_fee_bps": round(taker_fee * 10_000.0, 2) if taker_fee is not None else None,
        "model_pin_prob_sigma_12p5": round(pin_s12p5, 4),
        "model_pin_prob_sigma_14p0": round(pin_s14, 4),
        "model_pin_prob_sigma_15p5": round(pin_s15p5, 4),
        "vega_bps_per_pt_sigma": vega_per_pt_bps,
        "mid_ev_sigma_14p0_bps": mid_ev_s14_bps,
        "maker_ev_sigma_14p0_bps": maker_ev_s14_bps,
        "maker_ev_sigma_15p5_bps": maker_ev_s15p5_bps,
        "taker_ev_sigma_14p0_bps": taker_ev_s14_bps,
        "taker_ev_sigma_15p5_bps": taker_ev_s15p5_bps,
        "breakeven_sigma_mid_pts": be_sigma_mid,
        "breakeven_sigma_taker_pts": be_sigma_taker,
        "executable": False,
        "verdict": verdict,
    }


def _fetch_clob_book(token_id: str, clob_base: str = CLOB_API_BASE) -> dict[str, Any] | None:
    try:
        bk = fetch_json_https(f"{clob_base}/book?token_id={urllib.parse.quote(str(token_id))}", timeout_secs=8.0)
    except Exception:
        return None
    bids = sorted(
        [(float(b["price"]), float(b["size"])) for b in bk.get("bids", []) if float(b.get("size", 0)) > 0],
        key=lambda x: x[0],
        reverse=True,
    )
    asks = sorted(
        [(float(a["price"]), float(a["size"])) for a in bk.get("asks", []) if float(a.get("size", 0)) > 0],
        key=lambda x: x[0],
    )
    if not bids or not asks:
        return None
    bb, ba = bids[0][0], asks[0][0]
    if not (0.0 < bb < ba < 1.0):
        return None
    return {
        "bids": bids,
        "asks": asks,
        "best_bid": bb,
        "best_ask": ba,
        "mid": round(0.5 * (bb + ba), 6),
    }


def scan_live_nba_strangle_long_gamma(
    date_iso: str,
    *,
    clip_shares: float = 25.0,
    max_workers: int = 10,
    gamma_base: str = GAMMA_API_BASE,
    clob_base: str = CLOB_API_BASE,
) -> dict[str, Any]:
    """Scan live Polymarket NBA events for `date_iso` and price Moneyline + Alt-Spread Long-Gamma strangles."""
    # Discover active NBA events via Gamma tag/search pagination
    events: list[dict[str, Any]] = []
    seen: set[str] = set()
    for offset in range(0, 150, 25):
        page = fetch_json_https(
            f"{gamma_base}/events?active=true&closed=false&tag_slug=nba&limit=25&offset={offset}",
            timeout_secs=15.0,
        )
        if not isinstance(page, list) or not page:
            break
        for ev in page:
            slug = str(ev.get("slug") or "")
            if slug.startswith("nba-") and slug.endswith(f"-{date_iso}") and slug not in seen:
                seen.add(slug)
                events.append(ev)
        if len(page) < 25:
            break

    token_ids: set[str] = set()
    parsed_games: list[dict[str, Any]] = []
    for ev in events:
        slug = str(ev.get("slug") or "")
        mkts = [m for m in (ev.get("markets") or []) if m.get("active") and not m.get("closed")]
        ml_mkts = [m for m in mkts if m.get("sportsMarketType") == "moneyline"]
        sp_mkts = [m for m in mkts if m.get("sportsMarketType") == "spreads"]
        if not ml_mkts or not sp_mkts:
            continue
        ml = ml_mkts[0]
        try:
            ml_outs = json.loads(ml.get("outcomes") or "[]")
            ml_tids = json.loads(ml.get("clobTokenIds") or "[]")
        except (TypeError, ValueError):
            continue
        if len(ml_outs) != 2 or len(ml_tids) != 2:
            continue
        token_ids.add(str(ml_tids[0]))
        token_ids.add(str(ml_tids[1]))
        spread_entries = []
        for sp in sp_mkts:
            m_re = SPREAD_LINE_RE.search(str(sp.get("question") or ""))
            if not m_re:
                continue
            sp_team = m_re.group(1).strip()
            sp_line = float(m_re.group(2))
            if sp_line >= 0.0:
                continue  # Only negative favorite spreads (-K.5)
            try:
                sp_outs = json.loads(sp.get("outcomes") or "[]")
                sp_tids = json.loads(sp.get("clobTokenIds") or "[]")
            except (TypeError, ValueError):
                continue
            if len(sp_outs) < 1 or len(sp_tids) < 1:
                continue
            # Match outcome index for sp_team
            idx = 0
            for i, o in enumerate(sp_outs):
                if str(o).strip().lower() == sp_team.lower():
                    idx = i
                    break
            tid = str(sp_tids[idx])
            token_ids.add(tid)
            spread_entries.append({"team": sp_team, "line_abs": abs(sp_line), "token_id": tid})
        parsed_games.append({
            "slug": slug,
            "ml_outs": [str(ml_outs[0]), str(ml_outs[1])],
            "ml_tids": [str(ml_tids[0]), str(ml_tids[1])],
            "spreads": spread_entries,
        })

    books: dict[str, dict[str, Any]] = {}
    with ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = {pool.submit(_fetch_clob_book, tid, clob_base): tid for tid in token_ids}
        for fut in as_completed(futs):
            tid = futs[fut]
            bk = fut.result()
            if bk is not None:
                books[tid] = bk

    strangles: list[dict[str, Any]] = []
    for g in parsed_games:
        bk0 = books.get(g["ml_tids"][0])
        bk1 = books.get(g["ml_tids"][1])
        if not bk0 or not bk1:
            continue
        if bk0["mid"] >= bk1["mid"]:
            fav_team, fav_mid = g["ml_outs"][0], bk0["mid"]
            dog_team, dog_bk = g["ml_outs"][1], bk1
        else:
            fav_team, fav_mid = g["ml_outs"][1], bk1["mid"]
            dog_team, dog_bk = g["ml_outs"][0], bk0
        fav_spreads = [
            (sp, books[sp["token_id"]])
            for sp in g["spreads"]
            if sp["team"].lower() == fav_team.lower() and sp["token_id"] in books
        ]
        # Identify main 50% median spread line for Black-Scholes-style market-implied sigma calibration
        main_spread_abs = None
        if fav_spreads:
            best_main = min(fav_spreads, key=lambda pair: abs(pair[1]["mid"] - 0.5))
            if abs(best_main[1]["mid"] - 0.5) <= 0.12:
                main_spread_abs = best_main[0]["line_abs"]
        for sp, sp_bk in fav_spreads:
            strangles.append(
                evaluate_nba_strangle_from_books(
                    event_slug=g["slug"],
                    underdog_team=dog_team,
                    favorite_team=fav_team,
                    underdog_ml_book=dog_bk,
                    favorite_ml_mid=fav_mid,
                    spread_line_abs=sp["line_abs"],
                    fav_spread_book=sp_bk,
                    main_spread_abs=main_spread_abs,
                    clip_shares=clip_shares,
                )
            )

    strangles.sort(key=lambda r: r["maker_ev_sigma_14p0_bps"], reverse=True)
    return {
        "schema_version": LONG_GAMMA_STRANGLE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "date_iso": date_iso,
        "games_discovered": len(parsed_games),
        "l2_books_fetched": len(books),
        "strangles_evaluated": len(strangles),
        "summary": {
            "taker_candidates": sum(1 for r in strangles if r["verdict"] == "TAKER_LONG_GAMMA_CANDIDATE"),
            "maker_candidates": sum(1 for r in strangles if r["verdict"] == "MAKER_LONG_GAMMA_CANDIDATE"),
            "high_pace_maker_candidates": sum(1 for r in strangles if r["verdict"] == "HIGH_PACE_REGIME_MAKER_CANDIDATE"),
            "no_trade_efficient_pin": sum(1 for r in strangles if r["verdict"] == "NO_TRADE_EFFICIENT_PIN"),
        },
        "top_strangles": strangles[:25],
    }
