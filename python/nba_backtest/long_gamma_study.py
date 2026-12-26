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
import statistics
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
STRICT_THROUGH_TICK = 0.01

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


def calibrate_normal_margin_from_quotes(
    fav_win_prob: float,
    ref_spread_abs: float | None,
    ref_spread_prob: float | None = 0.5,
) -> tuple[float, float] | None:
    """Jointly solve `(mu, sigma_pts)` of `M ~ N(mu, sigma^2)` from `(P(M>0), K, P(M>K))`.

    Uses exact two-point inversion:
      z_ml = Phi^{-1}(P(M > 0)) = mu / sigma
      z_k  = Phi^{-1}(P(M > K)) = (mu - K) / sigma
      => sigma = K / (z_ml - z_k),  mu = z_ml * sigma.
    """
    if (
        ref_spread_abs is None
        or ref_spread_prob is None
        or not (0.01 < fav_win_prob < 0.99 and 0.01 < ref_spread_prob < 0.99 and ref_spread_abs > 0.0)
    ):
        return None
    z_ml = _norm_ppf(fav_win_prob)
    z_k = _norm_ppf(ref_spread_prob)
    dz = z_ml - z_k
    if dz <= 1e-4:
        return None
    sigma = float(ref_spread_abs) / dz
    mu = z_ml * sigma
    if not (math.isfinite(sigma) and math.isfinite(mu) and sigma > 0.0):
        return None
    return (mu, sigma)


def estimate_market_implied_sigma_pts(
    fav_win_prob: float,
    main_spread_abs: float | None,
    main_spread_prob: float | None = 0.5,
) -> float | None:
    """Invert NBA market-implied scoring dispersion (Black-Scholes-style IV) from ML + spread."""
    cal = calibrate_normal_margin_from_quotes(fav_win_prob, main_spread_abs, main_spread_prob)
    if cal is None:
        return None
    return round(cal[1], 2)


def solve_breakeven_sigma_pts(
    fav_win_prob: float,
    spread_line_abs: float,
    strangle_cost: float,
    main_spread_mu: float | None = None,
) -> float | None:
    """Solve minimum `sigma_pts` where `1 - P_pin(sigma) >= strangle_cost` (positive Long-Gamma EV).

    Returns `None` when `main_spread_mu > spread_line_abs` because `P_pin(sigma)` is not
    monotonically decreasing in `sigma` outside the pin corridor (not a Long-Gamma structure).
    """
    target_pin = 1.0 - float(strangle_cost)
    if target_pin <= 0.0:
        return None
    if target_pin >= 1.0:
        return 0.0
    if main_spread_mu is not None and math.isfinite(main_spread_mu) and main_spread_mu > spread_line_abs:
        return None
    # P_pin(sigma) is strictly decreasing in sigma_pts when 0 <= mu <= spread_line_abs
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
    """Strictly causal L2 Long-Gamma volatility-harvesting bracket replay across recorded NBA games.

    Mirrors `L2TapeShadowStateMachine::reconcile_frame` fail-closed semantics:
    - Cancels resting Maker quotes on acquisition errors, vanished-game frames,
      `fail_closed_blocked` / `post_game_settled`, or invalid/crossed/one-sided L2 books.
    - Enforces strict 1-cent trade-through (`STRICT_THROUGH_TICK = 0.01`) plus visible opposing
      depth >= `clip_shares` at or beyond the trade-through price for BOTH passive Maker entry
      and passive Maker take-profit exits.
    - Never fabricates full-size exits when bid depth < `clip_shares`: keeps positions open on
      illiquid stop-loss frames and marks illiquid terminal exits as `unclosed_illiquid`.
    """
    tp_prob = spec.tp_bps / 10_000.0
    sl_prob = (spec.sl_bps / 10_000.0) if spec.sl_bps is not None else None
    dip_offset = spec.dip_entry_offset_bps / 10_000.0
    ttl_ms = int(round(spec.quote_ttl_secs * 1000.0))

    quotes_posted = 0
    quotes_canceled_fail_closed = 0
    entries_filled = 0
    closed_entries = 0
    tp_harvests = 0
    sl_exits = 0
    terminal_exits = 0
    illiquid_sl_blocks = 0
    unclosed_illiquid_positions = 0
    illiquid_hold_baselines = 0
    total_pnl_bps = 0.0
    hold_control_pnl_bps = 0.0
    hold_control_count = 0
    trades: list[dict[str, Any]] = []

    for slug, pts in sorted(game_series.items()):
        # Last valid in-play L2 observation for terminal exit & buy-and-hold benchmark
        valid_inplay = [
            p for p in pts
            if not p.get("control_cancel_only")
            and p.get("book_valid")
            and p["phase"] in ("in_play_live_active", "in_play_dead_ball_intermission")
        ]
        if len(valid_inplay) < 2:
            continue

        last_valid_inplay = valid_inplay[-1]
        resting_entry: dict[str, Any] | None = None
        open_pos: dict[str, Any] | None = None

        for p in pts:
            ts = p["ts"]
            phase = p["phase"]
            is_control_cancel = bool(p.get("control_cancel_only")) or not bool(p.get("book_valid"))
            is_inplay = phase in ("in_play_live_active", "in_play_dead_ball_intermission")

            # Fail-closed cancel of resting Maker quotes on acquisition error, vanished game,
            # fail_closed_blocked, post_game_settled, or missing/crossed two-sided book.
            if is_control_cancel or phase in ("fail_closed_blocked", "post_game_settled"):
                if resting_entry is not None:
                    resting_entry = None
                    quotes_canceled_fail_closed += 1
                continue

            if not is_inplay:
                if resting_entry is not None and phase == "tipoff_freeze_cancel":
                    resting_entry = None
                    quotes_canceled_fail_closed += 1
                continue

            bb = p["best_bid"]
            ba = p["best_ask"]
            mid = p["mid"]
            bids = p["bids"]
            asks = p["asks"]

            # 1. Manage open position: check strict-through 0-fee Maker TP harvest, then fillable SL
            if open_pos is not None:
                tp_px = open_pos["tp_px"]
                tp_through_px = round(tp_px + STRICT_THROUGH_TICK, 4)
                if (
                    tp_through_px < 1.0
                    and bb >= tp_through_px - 1e-9
                    and _opposing_depth(bids, "sell", tp_through_px) >= spec.clip_shares - 1e-9
                ):
                    pnl_bps = (tp_px - open_pos["entry_px"]) * 10_000.0
                    total_pnl_bps += pnl_bps
                    closed_entries += 1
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
                    if not exit_walk["fillable"] or exit_walk["vwap"] is None:
                        # Fail-closed: do NOT synthesize full exit fill when bid depth < clip_shares
                        illiquid_sl_blocks += 1
                        continue
                    exit_px = exit_walk["vwap"]
                    fee_prob = polymarket_v2_taker_fee_per_share(exit_px, spec.fee_rate, 1.0)
                    pnl_bps = (exit_px - open_pos["entry_px"] - fee_prob) * 10_000.0
                    total_pnl_bps += pnl_bps
                    closed_entries += 1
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

            # 2. Check resting entry quote for strict 1c trade-through fill (>= clip_shares ask depth)
            if resting_entry is not None:
                if ts > resting_entry["posted_ts"] + ttl_ms:
                    resting_entry = None
                elif ts > resting_entry["posted_ts"]:
                    q_px = resting_entry["quote_px"]
                    entry_through_px = round(q_px - STRICT_THROUGH_TICK, 4)
                    if (
                        entry_through_px > 0.0
                        and ba <= entry_through_px + 1e-9
                        and _opposing_depth(asks, "buy", entry_through_px) >= spec.clip_shares - 1e-9
                    ):
                        entries_filled += 1
                        open_pos = {
                            "entry_px": q_px,
                            "entry_ts": ts,
                            "tp_px": min(0.98, round(q_px + tp_prob, 4)),
                        }
                        # Buy-and-hold control baseline: fail-closed if terminal bid depth < clip_shares
                        last_walk = _walk_l2_for_shares(last_valid_inplay["bids"], spec.clip_shares)
                        if last_walk["fillable"] and last_walk["vwap"] is not None:
                            last_exit_px = last_walk["vwap"]
                            last_fee = polymarket_v2_taker_fee_per_share(last_exit_px, spec.fee_rate, 1.0)
                            hold_control_pnl_bps += (last_exit_px - q_px - last_fee) * 10_000.0
                            hold_control_count += 1
                        else:
                            illiquid_hold_baselines += 1
                        resting_entry = None
                        # Immediately evaluate stop-loss on the fill frame itself (gap-down protection)
                        if sl_prob is not None and bb <= (open_pos["entry_px"] - sl_prob + 1e-9):
                            exit_walk = _walk_l2_for_shares(bids, spec.clip_shares)
                            if not exit_walk["fillable"] or exit_walk["vwap"] is None:
                                illiquid_sl_blocks += 1
                            else:
                                exit_px = exit_walk["vwap"]
                                fee_prob = polymarket_v2_taker_fee_per_share(exit_px, spec.fee_rate, 1.0)
                                pnl_bps = (exit_px - open_pos["entry_px"] - fee_prob) * 10_000.0
                                total_pnl_bps += pnl_bps
                                closed_entries += 1
                                sl_exits += 1
                                trades.append({
                                    "slug": slug,
                                    "entry_px": open_pos["entry_px"],
                                    "exit_px": exit_px,
                                    "exit_reason": "taker_stop_loss_on_fill_frame",
                                    "pnl_bps": round(pnl_bps, 2),
                                    "hold_secs": 0.0,
                                })
                                open_pos = None
                        continue

            # 3. Arm new passive 0-fee Maker entry in eligible phase & convexity band
            if resting_entry is None and open_pos is None and phase in spec.entry_phases:
                if spec.min_entry_mid <= mid <= spec.max_entry_mid:
                    target_px = round(max(0.02, min(bb, mid - dip_offset)), 2)
                    if target_px < ba - 1e-6:
                        resting_entry = {"quote_px": target_px, "posted_ts": ts}
                        quotes_posted += 1

        # Terminal liquidation of any still-open position at end of game tape (no synthetic fill)
        if open_pos is not None:
            exit_walk = _walk_l2_for_shares(last_valid_inplay["bids"], spec.clip_shares)
            if exit_walk["fillable"] and exit_walk["vwap"] is not None:
                exit_px = exit_walk["vwap"]
                fee_prob = polymarket_v2_taker_fee_per_share(exit_px, spec.fee_rate, 1.0)
                pnl_bps = (exit_px - open_pos["entry_px"] - fee_prob) * 10_000.0
                total_pnl_bps += pnl_bps
                closed_entries += 1
                terminal_exits += 1
                trades.append({
                    "slug": slug,
                    "entry_px": open_pos["entry_px"],
                    "exit_px": exit_px,
                    "exit_reason": "terminal_mark_to_bid_net_fee",
                    "pnl_bps": round(pnl_bps, 2),
                    "hold_secs": round((last_valid_inplay["ts"] - open_pos["entry_ts"]) / 1000.0, 1),
                })
            else:
                unclosed_illiquid_positions += 1
                trades.append({
                    "slug": slug,
                    "entry_px": open_pos["entry_px"],
                    "exit_px": None,
                    "exit_reason": "unclosed_illiquid_terminal",
                    "fillable_shares_at_terminal": exit_walk["filled_shares"],
                    "pnl_bps": None,
                    "hold_secs": round((last_valid_inplay["ts"] - open_pos["entry_ts"]) / 1000.0, 1),
                })

    fully_evaluable = unclosed_illiquid_positions == 0
    mean_pnl_bps = round(total_pnl_bps / closed_entries, 2) if (fully_evaluable and closed_entries > 0) else None
    mean_hold_bps = (
        round(hold_control_pnl_bps / hold_control_count, 2)
        if (illiquid_hold_baselines == 0 and hold_control_count > 0)
        else None
    )
    if not fully_evaluable:
        verdict = "UNEVALUABLE_ILLIQUID_EXIT"
    elif entries_filled < 15:
        verdict = "INSUFFICIENT_SAMPLES"
    elif mean_hold_bps is None:
        verdict = "UNEVALUABLE_CONTROL_BASELINE"
    elif mean_pnl_bps is not None and mean_pnl_bps > 0.0 and mean_pnl_bps > mean_hold_bps:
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
        "quotes_canceled_fail_closed": quotes_canceled_fail_closed,
        "entries_filled": entries_filled,
        "closed_entries": closed_entries,
        "fill_rate": round(entries_filled / quotes_posted, 4) if quotes_posted > 0 else 0.0,
        "tp_harvests": tp_harvests,
        "sl_exits": sl_exits,
        "terminal_exits": terminal_exits,
        "illiquid_sl_blocks": illiquid_sl_blocks,
        "unclosed_illiquid_positions": unclosed_illiquid_positions,
        "illiquid_hold_baselines": illiquid_hold_baselines,
        "total_pnl_bps": round(total_pnl_bps, 2) if fully_evaluable else None,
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
        acq_err = rec.get("acquisition_error")
        if acq_err:
            # Broadcast acquisition-error cancel control event to every previously seen game
            for slug in list(game_series.keys()):
                game_series[slug].append({
                    "ts": ts,
                    "phase": "fail_closed_blocked",
                    "control_cancel_only": True,
                    "book_valid": False,
                    "cancel_reason": f"acquisition_failure:{acq_err}",
                })
            continue

        seen_slugs: set[str] = set()
        for g in rec.get("games") or []:
            slug = str(g.get("poly_slug") or "")
            if not slug:
                continue
            seen_slugs.add(slug)
            phase = str(g.get("phase") or "unknown")
            aw = g.get("away_l2")
            bb = aw.get("best_bid") if isinstance(aw, dict) else None
            ba = aw.get("best_ask") if isinstance(aw, dict) else None
            mid = aw.get("mid_price") if isinstance(aw, dict) else None
            book_valid = (
                isinstance(aw, dict)
                and not aw.get("crossed")
                and isinstance(bb, (int, float))
                and isinstance(ba, (int, float))
                and isinstance(mid, (int, float))
                and 0.0 < bb < ba < 1.0
            )
            if not book_valid or phase == "fail_closed_blocked":
                game_series[slug].append({
                    "ts": ts,
                    "phase": phase,
                    "control_cancel_only": True,
                    "book_valid": False,
                    "cancel_reason": "fail_closed_or_invalid_book",
                })
                continue
            game_series[slug].append({
                "ts": ts,
                "phase": phase,
                "control_cancel_only": False,
                "book_valid": True,
                "best_bid": float(bb),
                "best_ask": float(ba),
                "mid": float(mid),
                "spread_bps": float(aw.get("spread_bps") or round((ba - bb) * 10_000.0, 2)),
                "bids": _parse_book_levels(aw.get("bids"), reverse=True),
                "asks": _parse_book_levels(aw.get("asks"), reverse=False),
            })

        # Any previously tracked game that disappeared from a live frame receives a cancel event
        for slug in list(game_series.keys()):
            if slug not in seen_slugs:
                game_series[slug].append({
                    "ts": ts,
                    "phase": "fail_closed_blocked",
                    "control_cancel_only": True,
                    "book_valid": False,
                    "cancel_reason": "vanished_from_feed",
                })

    volatility_profiles = []
    for slug, pts in sorted(game_series.items()):
        inplay = [
            p for p in pts
            if not p.get("control_cancel_only")
            and p.get("book_valid")
            and p["phase"] in ("in_play_live_active", "in_play_dead_ball_intermission")
        ]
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


class EmpiricalMarginModel:
    """Empirical NBA score-margin residual model conditioned on Spread Depth & O/U Pace.

    Replaces Gaussian right-tail assumptions with real season residual samples
    `r_i = actual_fav_margin - closing_vegas_spread`, shrinking to the spread bucket or
    pooled season distribution whenever a conditional cell has `< min_cell_n` games.
    """

    def __init__(self, games: list[dict[str, Any]], *, min_cell_n: int = 100) -> None:
        self.min_cell_n = max(10, int(min_cell_n))
        self.pooled: list[float] = []
        self.by_spread: dict[str, list[float]] = defaultdict(list)
        self.by_ou: dict[str, list[float]] = defaultdict(list)
        self.by_cell: dict[tuple[str, str], list[float]] = defaultdict(list)
        for g in games:
            r = g.get("residual")
            sp = g.get("closing_spread_abs")
            if not (isinstance(r, (int, float)) and math.isfinite(r) and isinstance(sp, (int, float)) and math.isfinite(sp)):
                continue
            rf = float(r)
            sb = self.spread_bucket(float(sp))
            self.pooled.append(rf)
            self.by_spread[sb].append(rf)
            ou = g.get("closing_ou")
            if isinstance(ou, (int, float)) and math.isfinite(ou):
                ob = self.ou_bucket(float(ou))
                self.by_ou[ob].append(rf)
                self.by_cell[(sb, ob)].append(rf)
        if not self.pooled:
            raise ValueError("EmpiricalMarginModel requires at least 1 valid game residual")

    @classmethod
    def from_json_file(cls, path: str | Path, *, min_cell_n: int = 100) -> EmpiricalMarginModel:
        raw = json.loads(Path(path).read_text(encoding="utf-8"))
        games = raw if isinstance(raw, list) else (raw.get("games") or [])
        return cls(games, min_cell_n=min_cell_n)

    @staticmethod
    def spread_bucket(spread_abs: float) -> str:
        if spread_abs <= 4.5:
            return "close_0_4p5"
        if spread_abs <= 8.5:
            return "mid_5_8p5"
        return "heavy_9plus"

    @staticmethod
    def ou_bucket(closing_ou: float) -> str:
        if closing_ou < 222.5:
            return "low_ou"
        if closing_ou <= 228.5:
            return "mid_ou"
        return "high_ou"

    def select_pool(
        self,
        *,
        main_spread_abs: float | None,
        closing_ou: float | None,
    ) -> tuple[str, list[float]]:
        sb = self.spread_bucket(main_spread_abs) if main_spread_abs is not None else None
        ob = self.ou_bucket(closing_ou) if closing_ou is not None else None
        if sb is not None and ob is not None:
            cell = self.by_cell.get((sb, ob), [])
            if len(cell) >= self.min_cell_n:
                return (f"{sb}__{ob}", cell)
        if sb is not None:
            sp_pool = self.by_spread.get(sb, [])
            if len(sp_pool) >= self.min_cell_n:
                return (sb, sp_pool)
        if ob is not None:
            ou_pool = self.by_ou.get(ob, [])
            if len(ou_pool) >= self.min_cell_n:
                return (ob, ou_pool)
        return ("pooled_season", self.pooled)

    def pin_corridor_prob(
        self,
        *,
        mu: float,
        spread_line_abs: float,
        main_spread_abs: float | None = None,
        closing_ou: float | None = None,
    ) -> dict[str, Any]:
        label, pool = self.select_pool(main_spread_abs=main_spread_abs, closing_ou=closing_ou)
        n = len(pool)
        mean_r = statistics.mean(pool)
        sigma_pts = statistics.stdev(pool) if n >= 2 else 14.0
        # Silverman Gaussian KDE smoothing eliminates integer/bin-edge quantization artifacts
        # while preserving empirical bucket variance, skewness, kurtosis, and tail truncation.
        # Also evaluate residual-scale perturbation (0.99x / 1.00x / 1.01x) on the SAME empirical
        # KDE distribution so skewed buckets never misclassify empirical negative-vega as Long-Gamma.
        def _kde_pin_at_scale(scale: float) -> float:
            eff_sigma = max(1e-6, sigma_pts * scale)
            bw_s = max(1.0, 1.06 * eff_sigma * (n ** (-0.2)))
            shrink_s = eff_sigma / math.sqrt(eff_sigma * eff_sigma + bw_s * bw_s)
            total = 0.0
            for r in pool:
                m_i = mu + (r - mean_r) * scale * shrink_s
                total += _norm_cdf((spread_line_abs - m_i) / bw_s) - _norm_cdf((0.0 - m_i) / bw_s)
            return max(0.0, min(1.0, total / n))

        bw = max(1.0, 1.06 * sigma_pts * (n ** (-0.2)))
        p_dn = _kde_pin_at_scale(0.99)
        p_pin = _kde_pin_at_scale(1.00)
        p_up = _kde_pin_at_scale(1.01)
        emp_vega_per_pct_bps = round(((1.0 - p_up) - (1.0 - p_dn)) / 2.0 * 10_000.0, 2)
        emp_is_long_gamma = bool(p_dn > p_pin > p_up and emp_vega_per_pct_bps > 0.0)
        se = math.sqrt(max(p_pin * (1.0 - p_pin), 1e-6) / n)
        return {
            "bucket_label": label,
            "sample_n": n,
            "bucket_sigma_pts": round(sigma_pts, 2),
            "kde_bandwidth_pts": round(bw, 2),
            "pin_prob": round(p_pin, 4),
            "empirical_is_long_gamma": emp_is_long_gamma,
            "empirical_vega_bps_per_pct_scale": emp_vega_per_pct_bps,
            "se_bps": round(se * 10_000.0, 1),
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
    main_spread_prob: float | None = None,
    empirical_model: EmpiricalMarginModel | None = None,
    closing_ou: float | None = None,
    vegas_fav_ml_prob: float | None = None,
    clip_shares: float = 25.0,
    fee_rate: float = POLYMARKET_SPORTS_V2_FEE_RATE,
) -> dict[str, Any]:
    """Evaluate one Moneyline + Alt-Spread Score-Margin Long-Gamma Strangle on real L2 books.

    - Jointly calibrates `(mu, sigma_implied)` from `(favorite_ml_mid, main_spread_abs, main_spread_prob)`
      so an off-50% reference spread never biases `mu` or manufactures phantom EV.
    - Applies strict anti-spread-mirage capping (`maker_ev <= mid_ev`).
    - Gates Long-Gamma candidacy on strictly positive volatility sensitivity (`vega > 0` and
      monotonically decreasing pin probability across `sigma in {12.5, 14.0, 15.5}`).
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

    ref_prob = main_spread_prob if main_spread_prob is not None else (0.5 if main_spread_abs is not None else None)
    cal = calibrate_normal_margin_from_quotes(favorite_ml_mid, main_spread_abs, ref_prob)
    calibrated_mu = cal[0] if cal is not None else None
    market_implied_sigma = round(cal[1], 2) if cal is not None else None

    pin_s12p5 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 12.5, main_spread_mu=calibrated_mu)
    pin_s14 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 14.0, main_spread_mu=calibrated_mu)
    pin_s15p5 = analytical_pin_corridor_prob(favorite_ml_mid, spread_line_abs, 15.5, main_spread_mu=calibrated_mu)
    vega_per_pt_bps = round(((1.0 - pin_s15p5) - (1.0 - pin_s14)) / 1.5 * 10_000.0, 2)
    is_long_gamma = bool(pin_s12p5 > pin_s14 > pin_s15p5 and vega_per_pt_bps > 0.0)

    mid_ev_s14_bps = round(((1.0 - pin_s14) - mid_cost) * 10_000.0, 2)
    mid_ev_s15p5_bps = round(((1.0 - pin_s15p5) - mid_cost) * 10_000.0, 2)
    # Anti-spread-mirage bound: conservative 0-fee Maker EV never exceeds structural midpoint EV
    raw_maker_ev_s14 = ((1.0 - pin_s14) - maker_cost) * 10_000.0
    raw_maker_ev_s15p5 = ((1.0 - pin_s15p5) - maker_cost) * 10_000.0
    maker_ev_s14_bps = round(min(mid_ev_s14_bps, raw_maker_ev_s14), 2)
    maker_ev_s15p5_bps = round(min(mid_ev_s15p5_bps, raw_maker_ev_s15p5), 2)
    taker_ev_s14_bps = round(((1.0 - pin_s14) - taker_cost) * 10_000.0, 2) if taker_cost is not None else None
    taker_ev_s15p5_bps = round(((1.0 - pin_s15p5) - taker_cost) * 10_000.0, 2) if taker_cost is not None else None

    be_sigma_mid = (
        solve_breakeven_sigma_pts(favorite_ml_mid, spread_line_abs, mid_cost, main_spread_mu=calibrated_mu)
        if is_long_gamma
        else None
    )
    be_sigma_taker = (
        solve_breakeven_sigma_pts(favorite_ml_mid, spread_line_abs, taker_cost, main_spread_mu=calibrated_mu)
        if (is_long_gamma and taker_cost is not None)
        else None
    )
    combined_spread_bps = round(((underdog_ml_book["best_ask"] - underdog_ml_book["best_bid"]) + (fav_spread_book["best_ask"] - fav_spread_book["best_bid"])) * 10_000.0, 1)

    has_positive_ev_and_tight_spread = combined_spread_bps <= 300.0 and (
        (taker_ev_s14_bps is not None and taker_ev_s14_bps >= 50.0)
        or maker_ev_s14_bps >= 100.0
        or maker_ev_s15p5_bps >= 100.0
    )

    # Optional empirical NBA season residual calibration (conditioned on spread depth & O/U pace)
    emp_info: dict[str, Any] | None = None
    emp_mid_ev_bps: float | None = None
    emp_maker_ev_bps: float | None = None
    emp_taker_ev_bps: float | None = None
    emp_mid_z: float | None = None
    emp_taker_z: float | None = None
    vegas_ml_dislocation_bps: float | None = None
    pure_empirical_vol_edge_bps: float | None = None

    if vegas_fav_ml_prob is not None and 0.01 < vegas_fav_ml_prob < 0.99:
        vegas_dog_fair = 1.0 - float(vegas_fav_ml_prob)
        vegas_ml_dislocation_bps = round((vegas_dog_fair - underdog_ml_book["mid"]) * 10_000.0, 2)

    if empirical_model is not None:
        mu_for_emp = calibrated_mu if calibrated_mu is not None else (_norm_ppf(favorite_ml_mid) * 14.0)
        emp_info = empirical_model.pin_corridor_prob(
            mu=mu_for_emp,
            spread_line_abs=spread_line_abs,
            main_spread_abs=main_spread_abs,
            closing_ou=closing_ou,
        )
        p_emp = emp_info["pin_prob"]
        se_bps = emp_info["se_bps"]
        emp_mid_ev_bps = round(((1.0 - p_emp) - mid_cost) * 10_000.0, 2)
        raw_emp_maker = ((1.0 - p_emp) - maker_cost) * 10_000.0
        emp_maker_ev_bps = round(min(emp_mid_ev_bps, raw_emp_maker), 2)
        emp_taker_ev_bps = round(((1.0 - p_emp) - taker_cost) * 10_000.0, 2) if taker_cost is not None else None
        if se_bps > 0.0:
            emp_mid_z = round(emp_mid_ev_bps / se_bps, 2)
            emp_taker_z = round(emp_taker_ev_bps / se_bps, 2) if emp_taker_ev_bps is not None else None
        if vegas_ml_dislocation_bps is not None:
            pure_empirical_vol_edge_bps = round(emp_mid_ev_bps - vegas_ml_dislocation_bps, 2)

    effective_long_gamma = (
        bool(emp_info["empirical_is_long_gamma"])
        if emp_info is not None
        else is_long_gamma
    )
    has_emp_positive_ev_and_tight_spread = (
        empirical_model is not None
        and combined_spread_bps <= 300.0
        and (
            (emp_taker_ev_bps is not None and emp_taker_ev_bps >= 50.0 and emp_taker_z is not None and emp_taker_z >= 1.5)
            or (emp_maker_ev_bps is not None and emp_maker_ev_bps >= 100.0 and emp_mid_z is not None and emp_mid_z >= 2.0)
        )
    )
    if not effective_long_gamma:
        verdict = (
            "NON_LONG_GAMMA_NEGATIVE_VEGA"
            if (has_emp_positive_ev_and_tight_spread if empirical_model is not None else has_positive_ev_and_tight_spread)
            else "NO_TRADE_EFFICIENT_PIN"
        )
    elif empirical_model is not None:
        # Strict empirical z-gated verdict (prevents slow-pace/heavy-spread Gaussian false positives)
        if (
            combined_spread_bps <= 300.0
            and emp_taker_ev_bps is not None
            and emp_taker_ev_bps >= 50.0
            and emp_taker_z is not None
            and emp_taker_z >= 1.5
        ):
            verdict = "EMPIRICAL_TAKER_LONG_GAMMA_CANDIDATE"
        elif (
            combined_spread_bps <= 300.0
            and emp_maker_ev_bps is not None
            and emp_maker_ev_bps >= 100.0
            and emp_mid_z is not None
            and emp_mid_z >= 2.0
        ):
            verdict = "EMPIRICAL_MAKER_LONG_GAMMA_CANDIDATE"
        else:
            verdict = "NO_TRADE_EFFICIENT_PIN"
    elif taker_ev_s14_bps is not None and taker_ev_s14_bps >= 50.0 and combined_spread_bps <= 300.0:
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
        "main_spread_prob": round(ref_prob, 4) if ref_prob is not None else None,
        "closing_ou": closing_ou,
        "calibrated_margin_mu_pts": round(calibrated_mu, 4) if calibrated_mu is not None else None,
        "market_implied_sigma_pts": market_implied_sigma,
        "is_long_gamma": effective_long_gamma,
        "normal_is_long_gamma": is_long_gamma,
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
        "empirical_calibration": emp_info,
        "empirical_mid_ev_bps": emp_mid_ev_bps,
        "empirical_maker_ev_bps": emp_maker_ev_bps,
        "empirical_taker_ev_bps": emp_taker_ev_bps,
        "empirical_mid_z_score": emp_mid_z,
        "empirical_taker_z_score": emp_taker_z,
        "vegas_ml_dislocation_bps": vegas_ml_dislocation_bps,
        "pure_empirical_vol_edge_bps": pure_empirical_vol_edge_bps,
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


def _fetch_espn_date_ou_map(date_iso: str) -> dict[tuple[str, str], float]:
    """Fetch today's Vegas Over/Under totals from ESPN public scoreboard (best-effort)."""
    compact = date_iso.replace("-", "")
    try:
        sb = fetch_json_https(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}",
            timeout_secs=10.0,
        )
    except Exception:
        return {}
    out: dict[tuple[str, str], float] = {}
    for ev in sb.get("events") or []:
        comps = (ev.get("competitions") or [{}])[0]
        odds = (comps.get("odds") or [{}])[0]
        ou = odds.get("overUnder")
        if not isinstance(ou, (int, float)):
            continue
        teams = comps.get("competitors") or []
        if len(teams) != 2:
            continue
        names = [str(t.get("team", {}).get("shortDisplayName") or "").strip().lower() for t in teams]
        if names[0] and names[1]:
            out[(names[0], names[1])] = float(ou)
            out[(names[1], names[0])] = float(ou)
    return out


def scan_live_nba_strangle_long_gamma(
    date_iso: str,
    *,
    clip_shares: float = 25.0,
    max_workers: int = 10,
    gamma_base: str = GAMMA_API_BASE,
    clob_base: str = CLOB_API_BASE,
    empirical_margins_path: str | Path | None = None,
) -> dict[str, Any]:
    """Scan live Polymarket NBA events for `date_iso` and price Moneyline + Alt-Spread Long-Gamma strangles."""
    emp_model = EmpiricalMarginModel.from_json_file(empirical_margins_path) if empirical_margins_path else None
    ou_map = _fetch_espn_date_ou_map(date_iso) if emp_model is not None else {}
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
        # Identify reference favorite spread closest to 50% and pass its actual observed mid
        # probability so `(mu, sigma_implied)` are solved jointly without median bias.
        main_spread_abs = None
        main_spread_prob = None
        eligible_refs = [
            pair for pair in fav_spreads
            if 0.15 <= pair[1]["mid"] <= 0.85 and fav_mid > pair[1]["mid"] + 0.01
        ]
        if eligible_refs:
            best_main = min(eligible_refs, key=lambda pair: abs(pair[1]["mid"] - 0.5))
            main_spread_abs = best_main[0]["line_abs"]
            main_spread_prob = best_main[1]["mid"]
        closing_ou = ou_map.get((fav_team.strip().lower(), dog_team.strip().lower()))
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
                    main_spread_prob=main_spread_prob,
                    empirical_model=emp_model,
                    closing_ou=closing_ou,
                    clip_shares=clip_shares,
                )
            )

    if emp_model is not None:
        strangles.sort(
            key=lambda r: (r["is_long_gamma"], r["empirical_maker_ev_bps"] if r["empirical_maker_ev_bps"] is not None else -1e9),
            reverse=True,
        )
    else:
        strangles.sort(key=lambda r: (r["is_long_gamma"], r["maker_ev_sigma_14p0_bps"]), reverse=True)
    return {
        "schema_version": LONG_GAMMA_STRANGLE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "date_iso": date_iso,
        "empirical_calibration_enabled": emp_model is not None,
        "games_discovered": len(parsed_games),
        "l2_books_fetched": len(books),
        "strangles_evaluated": len(strangles),
        "summary": {
            "empirical_taker_candidates": sum(1 for r in strangles if r["verdict"] == "EMPIRICAL_TAKER_LONG_GAMMA_CANDIDATE"),
            "empirical_maker_candidates": sum(1 for r in strangles if r["verdict"] == "EMPIRICAL_MAKER_LONG_GAMMA_CANDIDATE"),
            "taker_candidates": sum(1 for r in strangles if r["verdict"] == "TAKER_LONG_GAMMA_CANDIDATE"),
            "maker_candidates": sum(1 for r in strangles if r["verdict"] == "MAKER_LONG_GAMMA_CANDIDATE"),
            "high_pace_maker_candidates": sum(1 for r in strangles if r["verdict"] == "HIGH_PACE_REGIME_MAKER_CANDIDATE"),
            "non_long_gamma_negative_vega": sum(1 for r in strangles if r["verdict"] == "NON_LONG_GAMMA_NEGATIVE_VEGA"),
            "no_trade_efficient_pin": sum(1 for r in strangles if r["verdict"] == "NO_TRADE_EFFICIENT_PIN"),
        },
        "top_strangles": strangles[:25],
    }
