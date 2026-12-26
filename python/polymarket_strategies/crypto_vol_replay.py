"""Strict-PIT 0-Fee Maker Fill & Multi-Horizon Markout Replay for Route 1 Crypto Vol Surface Tapes.

SHADOW_ONLY_ZERO_REAL_MONEY — offline causal L2 replay on `monday.polymarket_crypto_vol_surface.v1`.

Key scientific controls:
  1. Integrity First: Calls `verify_crypto_vol_tape()` fail-closed (RFC-8785 JCS SHA-256 chain,
     trailing newline, and monotonic `captured_utc_ms`) before simulating a single quote.
  2. Zero Survivorship Bias: Consumes full per-frame `legs_l2` for all evaluated legs. Any leg
     that vanishes from a frame or has an invalid/crossed book immediately cancels resting Maker
     quotes fail-closed.
  3. Strict 1-Cent Trade-Through (`STRICT_THROUGH_TICK = 0.01`):
     - `BUY_YES` at `q_yes` fills ONLY if a strictly later valid frame within `quote_ttl_secs`
       has `best_ask <= q_yes - 0.01` AND visible ask depth at `<= q_yes - 0.01` >= `clip_shares`.
     - `BUY_NO` at `q_no = 1 - q_yes_ask` (equivalently resting a passive YES ask at `q_yes_ask`)
       fills ONLY if a strictly later valid frame has `best_bid >= q_yes_ask + 0.01` AND visible
       bid depth at `>= q_yes_ask + 0.01` >= `clip_shares`.
  4. Disentangled Economic Arms + Paired Naive Control:
     - `upside_lottery_buy_no`: `BUY_NO` on `one_touch_up` (pure retail breakout overpricing).
     - `european_digital_bl_maker`: `BUY_YES`/`BUY_NO` on `european_digital` (`-dC/dK` fair value).
     - `downside_skew_buy_yes_unhedged`: `BUY_YES` on `one_touch_down` (explicitly marked
       `requires_deribit_put_hedge_for_pure_arb: True` due to Deribit Q-measure crash VRP).
     - `naive_control_no_deribit_filter`: Paired baseline quoting the same legs without Deribit
       fair-value gating.
  5. Per-Level Nonlinear V2 Fee Liquidation Markout:
     - Evaluates `60s / 300s / 900s / 3600s` forward L2 liquidation markouts using per-level V2
       fee accumulation (`0.072`); missing or illiquid horizon books are never fabricated.
"""

from __future__ import annotations

import hashlib
import json
import math
from collections import defaultdict
from pathlib import Path
from typing import Any

from python.nba_backtest.long_gamma_study import STRICT_THROUGH_TICK
from python.nba_backtest.spec import EXECUTION_MODE, sha256_jcs_value

from .crypto_vol_surface import (
    CRYPTO_VOL_SURFACE_SCHEMA,
    POLYMARKET_CRYPTO_V2_FEE_RATE,
    _walk_l2_for_shares,
)

CRYPTO_VOL_REPLAY_SCHEMA = "monday.polymarket_crypto_vol_replay.v1"


def _parse_levels(raw: list[Any] | None, *, reverse: bool) -> list[tuple[float, float]]:
    out: list[tuple[float, float]] = []
    for row in raw or []:
        if isinstance(row, (list, tuple)) and len(row) >= 2:
            px, sz = float(row[0]), float(row[1])
        elif isinstance(row, dict):
            px, sz = float(row.get("price", 0.0)), float(row.get("size", 0.0))
        else:
            continue
        if math.isfinite(px) and math.isfinite(sz) and 0.0 < px < 1.0 and sz > 0.0:
            out.append((px, sz))
    out.sort(key=lambda x: x[0], reverse=reverse)
    return out


def _opposing_depth(levels: list[tuple[float, float]], side: str, limit_px: float) -> float:
    total = 0.0
    for px, sz in levels:
        if side == "buy" and px <= limit_px + 1e-9:
            total += sz
        elif side == "sell" and px >= limit_px - 1e-9:
            total += sz
    return total


def _eval_horizon_markout(
    pts: list[dict[str, Any]],
    start_idx: int,
    *,
    fill_ts: int,
    tape_last_ts: int,
    side: str,
    entry_px: float,
    horizon_secs: int,
    horizon_tol_secs: float,
    clip_shares: float,
    fee_rate: float,
) -> dict[str, Any]:
    """Find first valid frame in `[fill_ts + h, fill_ts + h + tol]` and price per-level L2 exit."""
    target_ms = fill_ts + horizon_secs * 1000
    max_ms = target_ms + int(round(horizon_tol_secs * 1000.0))

    # Only mark `beyond_tape_end` when the global tape itself has not reached `target_ms`
    if tape_last_ts < target_ms:
        return {"status": "beyond_tape_end"}

    chosen = None
    for j in range(start_idx + 1, len(pts)):
        p = pts[j]
        if p["ts"] < target_ms:
            continue
        if p["ts"] > max_ms:
            break
        if p.get("control_cancel_only") or not p.get("book_valid"):
            continue
        chosen = p
        break

    if chosen is None:
        return {"status": "missing_or_invalid_book"}

    mid_yes = chosen["mid_yes"]
    fair_yes = chosen.get("deribit_fair_yes")
    if side == "BUY_YES":
        mid_markout_bps = (mid_yes - entry_px) * 10_000.0
        fair_markout_bps = ((fair_yes - entry_px) * 10_000.0) if fair_yes is not None else None
        walk = _walk_l2_for_shares(chosen["bids"], clip_shares, fee_rate=fee_rate)
        if not walk["fillable"] or walk["vwap"] is None or walk["avg_fee_per_share"] is None:
            return {"status": "illiquid_exit", "mid_markout_bps": round(mid_markout_bps, 2)}
        liq_markout_bps = (walk["vwap"] - walk["avg_fee_per_share"] - entry_px) * 10_000.0
    else:
        # BUY_NO: exit by selling NO == buying YES from asks; p*(1-p) fee is symmetric in p and (1-p)
        no_mid = 1.0 - mid_yes
        mid_markout_bps = (no_mid - entry_px) * 10_000.0
        fair_markout_bps = (((1.0 - fair_yes) - entry_px) * 10_000.0) if fair_yes is not None else None
        no_bids = [(round(1.0 - px, 6), sz) for px, sz in chosen["asks"]]
        no_bids.sort(key=lambda x: x[0], reverse=True)
        walk = _walk_l2_for_shares(no_bids, clip_shares, fee_rate=fee_rate)
        if not walk["fillable"] or walk["vwap"] is None or walk["avg_fee_per_share"] is None:
            return {"status": "illiquid_exit", "mid_markout_bps": round(mid_markout_bps, 2)}
        liq_markout_bps = (walk["vwap"] - walk["avg_fee_per_share"] - entry_px) * 10_000.0

    return {
        "status": "resolved",
        "actual_horizon_secs": round((chosen["ts"] - fill_ts) / 1000.0, 1),
        "mid_markout_bps": round(mid_markout_bps, 2),
        "liq_markout_bps": round(liq_markout_bps, 2),
        "deribit_fair_markout_bps": round(fair_markout_bps, 2) if fair_markout_bps is not None else None,
        "adverse_selected": mid_markout_bps < 0.0,
    }


def _simulate_arm(
    series_by_tid: dict[str, list[dict[str, Any]]],
    *,
    arm_name: str,
    tape_last_ts: int,
    payoff_filter: tuple[str, ...],
    side_filter: tuple[str, ...],
    min_edge_bps: float | None,
    naive_fixed_side: str | None = None,
    max_spread_bps: float = 300.0,
    quote_ttl_secs: float = 300.0,
    clip_shares: float = 25.0,
    horizons_secs: tuple[int, ...] = (60, 300, 900, 3600),
    horizon_tol_secs: float = 90.0,
    fee_rate: float = POLYMARKET_CRYPTO_V2_FEE_RATE,
    min_samples: int = 20,
    requires_deribit_hedge: bool = False,
) -> dict[str, Any]:
    ttl_ms = int(round(quote_ttl_secs * 1000.0))
    quotes_posted = 0
    cancels_fail_closed = 0
    fills: list[dict[str, Any]] = []

    for tid, pts in sorted(series_by_tid.items()):
        resting: dict[str, Any] | None = None
        cooldown_until_ms = 0
        # Causal token-local deterministic side selector (independent of future tokens in tape)
        tid_bucket = int(hashlib.sha256(tid.encode("utf-8")).hexdigest()[:8], 16)

        for idx, p in enumerate(pts):
            ts = int(p["ts"])
            if p.get("control_cancel_only") or not p.get("book_valid"):
                if resting is not None:
                    resting = None
                    cancels_fail_closed += 1
                continue

            bb = p["best_bid"]
            ba = p["best_ask"]
            bids = p["bids"]
            asks = p["asks"]
            payoff = p["payoff_type"]
            if payoff not in payoff_filter:
                if resting is not None:
                    resting = None
                continue

            # 1. Check strict 1-cent trade-through fill on resting Maker quote
            if resting is not None:
                if ts > resting["posted_ts"] + ttl_ms:
                    resting = None
                elif ts > resting["posted_ts"]:
                    filled = False
                    if resting["side"] == "BUY_YES":
                        thru = round(resting["quote_px"] - STRICT_THROUGH_TICK, 4)
                        if thru > 0.0 and ba <= thru + 1e-9 and _opposing_depth(asks, "buy", thru) >= clip_shares - 1e-9:
                            filled = True
                    else:
                        # BUY_NO at q_no == passive SELL_YES at q_yes_ask = 1 - q_no
                        q_yes_ask = resting["yes_ask_px"]
                        thru = round(q_yes_ask + STRICT_THROUGH_TICK, 4)
                        if thru < 1.0 and bb >= thru - 1e-9 and _opposing_depth(bids, "sell", thru) >= clip_shares - 1e-9:
                            filled = True
                    if filled:
                        h_res = {}
                        for h in horizons_secs:
                            h_res[f"{h}s"] = _eval_horizon_markout(
                                pts,
                                idx,
                                fill_ts=ts,
                                tape_last_ts=tape_last_ts,
                                side=resting["side"],
                                entry_px=resting["quote_px"],
                                horizon_secs=h,
                                horizon_tol_secs=horizon_tol_secs,
                                clip_shares=clip_shares,
                                fee_rate=fee_rate,
                            )
                        fills.append({
                            "token_id": tid,
                            "asset": p["asset"],
                            "event_slug": p["event_slug"],
                            "payoff_type": payoff,
                            "strike_usd": p["strike_usd"],
                            "side": resting["side"],
                            "entry_px": resting["quote_px"],
                            "signal_edge_bps": resting["signal_edge_bps"],
                            "time_to_fill_secs": round((ts - resting["posted_ts"]) / 1000.0, 1),
                            "horizons": h_res,
                        })
                        resting = None
                        cooldown_until_ms = ts + ttl_ms
                        continue

            # 2. Post new passive 0-fee Maker quote if eligible
            if resting is None and ts >= cooldown_until_ms:
                if p["spread_bps"] > max_spread_bps:
                    continue
                if min_edge_bps is not None:
                    sig_side = p["recommended_side"]
                    sig_edge = p["maker_edge_bps"]
                    if sig_side not in side_filter or sig_edge < min_edge_bps:
                        continue
                else:
                    # Strictly Deribit-blind naive control: NEVER reads `recommended_side` or future tokens
                    if naive_fixed_side is not None:
                        sig_side = naive_fixed_side
                    else:
                        sig_side = side_filter[tid_bucket % len(side_filter)]
                    sig_edge = 0.0

                if sig_side == "BUY_YES":
                    if 0.02 <= bb < ba - 1e-6:
                        resting = {"side": "BUY_YES", "quote_px": bb, "posted_ts": ts, "signal_edge_bps": sig_edge}
                        quotes_posted += 1
                else:
                    q_no = round(1.0 - ba, 4)
                    if 0.02 <= q_no <= 0.98 and bb < ba - 1e-6:
                        resting = {
                            "side": "BUY_NO",
                            "quote_px": q_no,
                            "yes_ask_px": ba,
                            "posted_ts": ts,
                            "signal_edge_bps": sig_edge,
                        }
                        quotes_posted += 1

    # Aggregate horizon metrics honestly
    horizon_summary: dict[str, Any] = {}
    for h in horizons_secs:
        hk = f"{h}s"
        resolved = [f["horizons"][hk] for f in fills if f["horizons"][hk]["status"] == "resolved"]
        illiquid = sum(1 for f in fills if f["horizons"][hk]["status"] in ("illiquid_exit", "missing_or_invalid_book"))
        beyond = sum(1 for f in fills if f["horizons"][hk]["status"] == "beyond_tape_end")
        if resolved:
            mean_mid = round(sum(r["mid_markout_bps"] for r in resolved) / len(resolved), 2)
            mean_liq = round(sum(r["liq_markout_bps"] for r in resolved) / len(resolved), 2)
            fair_vals = [r["deribit_fair_markout_bps"] for r in resolved if r["deribit_fair_markout_bps"] is not None]
            mean_fair = round(sum(fair_vals) / len(fair_vals), 2) if fair_vals else None
            adv_rate = round(sum(1 for r in resolved if r["adverse_selected"]) / len(resolved), 4)
        else:
            mean_mid = mean_liq = mean_fair = adv_rate = None
        horizon_summary[hk] = {
            "resolved_count": len(resolved),
            "illiquid_or_missing_count": illiquid,
            "beyond_tape_end_count": beyond,
            "mean_mid_markout_bps": mean_mid,
            "mean_liq_markout_bps": mean_liq,
            "mean_deribit_fair_markout_bps": mean_fair,
            "adverse_selection_rate": adv_rate,
        }

    # Gate verdict strictly on 300s liquidation markout (fail-closed on illiquid exits or low samples)
    h_gate = horizon_summary.get("300s") or horizon_summary[f"{horizons_secs[0]}s"]
    if h_gate["illiquid_or_missing_count"] > 0:
        verdict = "UNEVALUABLE_ILLIQUID_OR_MISSING_EXIT"
    elif h_gate["resolved_count"] < min_samples:
        verdict = "INSUFFICIENT_SAMPLES"
    elif h_gate["mean_liq_markout_bps"] is not None and h_gate["mean_liq_markout_bps"] > 0.0:
        verdict = (
            "SHADOW_CANDIDATE_REQUIRES_DERIBIT_HEDGE"
            if requires_deribit_hedge
            else "SHADOW_CANDIDATE_POSITIVE_LIQ_MARKOUT"
        )
    else:
        verdict = "NO_PROMOTION_NEGATIVE_LIQ_MARKOUT"

    return {
        "arm_name": arm_name,
        "executable": False,
        "requires_deribit_put_hedge_for_pure_arb": requires_deribit_hedge,
        "min_edge_bps": min_edge_bps,
        "quotes_posted": quotes_posted,
        "cancels_fail_closed": cancels_fail_closed,
        "fills_count": len(fills),
        "fill_rate": round(len(fills) / quotes_posted, 4) if quotes_posted > 0 else 0.0,
        "horizons": horizon_summary,
        "verdict": verdict,
        "sample_fills": fills[:10],
    }


def _load_verified_tape_snapshot(tape_path: str | Path) -> tuple[list[dict[str, Any]], str, int]:
    """Read immutable tape bytes once, fail-closed verify JCS hash chain + monotonicity, and return frames."""
    p = Path(tape_path)
    if not p.exists() or p.stat().st_size == 0:
        return ([], "0" * 64, -1)
    raw_bytes = p.read_bytes()
    if not raw_bytes.endswith(b"\n"):
        raise ValueError(f"Corrupted tape {p}: truncated tail without trailing newline")
    expected_prev = "0" * 64
    prev_ts = -1
    frames: list[dict[str, Any]] = []
    for line_no, raw in enumerate(raw_bytes.decode("utf-8").splitlines(), start=1):
        ln = raw.strip()
        if not ln:
            raise ValueError(f"Corrupted tape {p} line {line_no}: unexpected blank line")
        rec = json.loads(ln)
        if rec.get("schema_version") != CRYPTO_VOL_SURFACE_SCHEMA:
            raise ValueError(f"Corrupted tape {p} line {line_no}: unexpected schema_version={rec.get('schema_version')}")
        if rec.get("execution_mode") != EXECUTION_MODE:
            raise ValueError(f"Corrupted tape {p} line {line_no}: non-shadow execution_mode={rec.get('execution_mode')}")
        rec_hash = rec.get("frame_sha256")
        if not isinstance(rec_hash, str) or len(rec_hash) != 64:
            raise ValueError(f"Corrupted tape {p} line {line_no}: invalid frame_sha256")
        if rec.get("prev_frame_sha256") != expected_prev:
            raise ValueError(f"Corrupted tape {p} line {line_no}: prev_frame_sha256 chain mismatch")
        body = {k: v for k, v in rec.items() if k != "frame_sha256"}
        if sha256_jcs_value(body) != rec_hash:
            raise ValueError(f"Corrupted tape {p} line {line_no}: RFC-8785 JCS SHA-256 mismatch")
        ts = int(rec.get("captured_utc_ms") or 0)
        if ts < prev_ts:
            raise ValueError(f"Corrupted tape {p} line {line_no}: non-monotonic captured_utc_ms")
        prev_ts = ts
        expected_prev = rec_hash
        frames.append(rec)
    return (frames, expected_prev, prev_ts)


def replay_crypto_vol_tape(
    tape_path: str | Path,
    *,
    min_edge_bps: float = 150.0,
    quote_ttl_secs: float = 300.0,
    clip_shares: float = 25.0,
    min_samples: int = 20,
) -> dict[str, Any]:
    """Verify immutable hash-chained crypto vol surface snapshot once and run strict-PIT 0-fee Maker replay."""
    frames, tail_sha, last_ts = _load_verified_tape_snapshot(tape_path)
    frame_count = len(frames)
    series: dict[str, list[dict[str, Any]]] = defaultdict(list)
    frames_with_full_l2 = 0
    first_ts: int | None = None

    for rec in frames:
        ts = int(rec["captured_utc_ms"])
        if first_ts is None:
            first_ts = ts
        legs = rec.get("legs_l2")
        if not isinstance(legs, list) or not legs:
            # Frame lacks full_l2 snapshot: cancel any previously tracked resting quotes fail-closed
            for tid in list(series.keys()):
                series[tid].append({"ts": ts, "control_cancel_only": True, "book_valid": False})
            continue
        frames_with_full_l2 += 1
        seen: set[str] = set()
        for leg in legs:
            tid = str(leg.get("token_id") or "")
            if not tid:
                continue
            seen.add(tid)
            bids = _parse_levels(leg.get("bids"), reverse=True)
            asks = _parse_levels(leg.get("asks"), reverse=False)
            if not bids or not asks or not (0.0 < bids[0][0] < asks[0][0] < 1.0):
                series[tid].append({"ts": ts, "control_cancel_only": True, "book_valid": False})
                continue
            bb, ba = bids[0][0], asks[0][0]
            series[tid].append({
                "ts": ts,
                "control_cancel_only": False,
                "book_valid": True,
                "asset": str(leg.get("asset") or ""),
                "event_slug": str(leg.get("event_slug") or ""),
                "payoff_type": str(leg.get("payoff_type") or ""),
                "strike_usd": float(leg.get("strike_usd") or 0.0),
                "deribit_fair_yes": float(leg["deribit_fair_yes"]) if leg.get("deribit_fair_yes") is not None else None,
                "recommended_side": str(leg.get("recommended_side") or "BUY_YES"),
                "maker_edge_bps": float(leg.get("maker_edge_bps") or 0.0),
                "spread_bps": float(leg.get("spread_bps") or round((ba - bb) * 10_000.0, 1)),
                "best_bid": bb,
                "best_ask": ba,
                "mid_yes": round(0.5 * (bb + ba), 6),
                "bids": bids,
                "asks": asks,
            })
        for tid in list(series.keys()):
            if tid not in seen:
                series[tid].append({"ts": ts, "control_cancel_only": True, "book_valid": False})

    arms = {
        "upside_lottery_buy_no": _simulate_arm(
            series,
            arm_name="upside_lottery_buy_no",
            tape_last_ts=last_ts,
            payoff_filter=("one_touch_up",),
            side_filter=("BUY_NO",),
            min_edge_bps=min_edge_bps,
            quote_ttl_secs=quote_ttl_secs,
            clip_shares=clip_shares,
            min_samples=min_samples,
            requires_deribit_hedge=False,
        ),
        "european_digital_bl_maker": _simulate_arm(
            series,
            arm_name="european_digital_bl_maker",
            tape_last_ts=last_ts,
            payoff_filter=("european_digital",),
            side_filter=("BUY_YES", "BUY_NO"),
            min_edge_bps=min_edge_bps,
            quote_ttl_secs=quote_ttl_secs,
            clip_shares=clip_shares,
            min_samples=min_samples,
            requires_deribit_hedge=False,
        ),
        "downside_skew_buy_yes_unhedged": _simulate_arm(
            series,
            arm_name="downside_skew_buy_yes_unhedged",
            tape_last_ts=last_ts,
            payoff_filter=("one_touch_down",),
            side_filter=("BUY_YES",),
            min_edge_bps=min_edge_bps,
            quote_ttl_secs=quote_ttl_secs,
            clip_shares=clip_shares,
            min_samples=min_samples,
            requires_deribit_hedge=True,
        ),
        "naive_control_upside_buy_no": _simulate_arm(
            series,
            arm_name="naive_control_upside_buy_no",
            tape_last_ts=last_ts,
            payoff_filter=("one_touch_up",),
            side_filter=("BUY_NO",),
            min_edge_bps=None,
            naive_fixed_side="BUY_NO",
            quote_ttl_secs=quote_ttl_secs,
            clip_shares=clip_shares,
            min_samples=min_samples,
            requires_deribit_hedge=False,
        ),
        "naive_control_digital_blind": _simulate_arm(
            series,
            arm_name="naive_control_digital_blind",
            tape_last_ts=last_ts,
            payoff_filter=("european_digital",),
            side_filter=("BUY_YES", "BUY_NO"),
            min_edge_bps=None,
            quote_ttl_secs=quote_ttl_secs,
            clip_shares=clip_shares,
            min_samples=min_samples,
            requires_deribit_hedge=False,
        ),
    }

    # Gate candidate promotion against its matched Deribit-blind paired control on 300s liq markout
    for arm_key, ctrl_key in (
        ("upside_lottery_buy_no", "naive_control_upside_buy_no"),
        ("european_digital_bl_maker", "naive_control_digital_blind"),
    ):
        arm = arms[arm_key]
        ctrl_300 = arms[ctrl_key]["horizons"]["300s"]
        if arm["verdict"] == "SHADOW_CANDIDATE_POSITIVE_LIQ_MARKOUT":
            if ctrl_300["illiquid_or_missing_count"] > 0 or ctrl_300["resolved_count"] < min_samples:
                arm["verdict"] = "UNEVALUABLE_CONTROL_BASELINE"
            elif ctrl_300["mean_liq_markout_bps"] is not None and arm["horizons"]["300s"]["mean_liq_markout_bps"] <= ctrl_300["mean_liq_markout_bps"]:
                arm["verdict"] = "NO_PROMOTION_UNDERPERFORMS_NAIVE_CONTROL"

    return {
        "schema_version": CRYPTO_VOL_REPLAY_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "tape_path": str(tape_path),
        "verified_frame_count": frame_count,
        "frames_with_full_l2": frames_with_full_l2,
        "tail_frame_sha256": tail_sha,
        "tape_span_secs": round((last_ts - first_ts) / 1000.0, 1) if (first_ts is not None and last_ts >= first_ts) else 0.0,
        "unique_legs_tracked": len(series),
        "replay_params": {
            "min_edge_bps": min_edge_bps,
            "quote_ttl_secs": quote_ttl_secs,
            "clip_shares": clip_shares,
            "min_samples": min_samples,
            "fee_rate": POLYMARKET_CRYPTO_V2_FEE_RATE,
        },
        "arms": arms,
    }
