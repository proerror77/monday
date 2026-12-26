"""Strict-PIT Shock-Gated 0-Fee Avellaneda-Stoikov Two-Sided Market Making Replay Engine.

SHADOW_ONLY_ZERO_REAL_MONEY — offline causal L2 replay on recorded NBA & Combinatorial tapes.

Design principles (strictly causal, zero future-peeking):
  1. Fee Asymmetry Harvest: Polymarket charges 0% Maker fee vs V2 Taker fee (`p*(1-p)*rate`).
     A passive two-sided market maker earns the bid-ask spread when price oscillates, and loses
     money ONLY to adverse selection (informed flow / jumps).
  2. Strict 1-Cent Trade-Through (`STRICT_THROUGH_TICK = 0.01`):
     - Passive BUY bid at `q_bid` fills ONLY if a strictly later valid frame has
       `best_ask <= q_bid - 0.01` AND visible ask depth at `<= q_bid - 0.01` >= `clip_shares`.
     - Passive SELL ask at `q_ask` fills ONLY if a strictly later valid frame has
       `best_bid >= q_ask + 0.01` AND visible bid depth at `>= q_ask + 0.01` >= `clip_shares`.
  3. Causal Shock Shield (NO future-peeking cancels):
     - If a shock jump (`|d_mid| >= jump_cancel_bps`) occurs between frame `t-1` and `t`, quotes
       already resting from `t-1` STILL honestly suffer fills on frame `t` before the shield
       triggers cooldown on `t` and suppresses re-quoting for `shock_cooldown_secs`.
     - Acquisition errors, `fail_closed_blocked`, vanished markets, and crossed/invalid books
       cancel resting quotes fail-closed (mirroring `L2TapeShadowStateMachine::reconcile_frame`).
  4. Avellaneda-Stoikov Inventory Skew + Fail-Closed Terminal Liquidation:
     - Reservation price shifts linearly with inventory (`r = mid - skew_per_clip * q / clip`),
       capping inventory at `max_inventory_clips * clip_shares`.
     - Remaining terminal inventory is liquidated by walking real terminal L2 depth minus V2
       Taker fees; if terminal depth is insufficient, refuses synthetic fill (`UNEVALUABLE_ILLIQUID_TERMINAL`).
  5. Paired A/B Control:
     - Runs BOTH `shock_gated_as_mm` and `ungated_naive_mm` on identical recorded frames so
       adverse-selection savings are directly measured.
"""

from __future__ import annotations

import json
import math
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from python.nba_backtest.long_gamma_study import (
    STRICT_THROUGH_TICK,
    load_verified_nba_l2_tape,
)
from python.nba_backtest.spec import (
    EXECUTION_MODE,
    polymarket_v2_taker_fee_per_share,
)

SHOCK_GATED_MM_SCHEMA = "monday.polymarket_shock_gated_mm_replay.v1"
DEFAULT_V2_FEE_RATE = 0.030


@dataclass(frozen=True)
class ShockGatedMMSpec:
    clip_shares: float = 25.0
    max_inventory_clips: int = 2
    min_mid: float = 0.15
    max_mid: float = 0.85
    max_book_spread_bps: float = 400.0
    extra_half_spread_bps: float = 100.0  # post 1c behind tight BBO to cushion 1c trade-through adverse selection
    inventory_skew_bps_per_clip: float = 50.0
    jump_cancel_bps: float | None = 250.0  # None = ungated naive control
    shock_cooldown_secs: float = 90.0
    allowed_phases: tuple[str, ...] | None = None  # e.g. ("in_play_dead_ball_intermission",) for NBA
    fee_rate: float = DEFAULT_V2_FEE_RATE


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


def _walk_l2_for_shares(
    levels: list[tuple[float, float]],
    target_shares: float,
    *,
    fee_rate: float = 0.0,
) -> dict[str, Any]:
    if target_shares <= 0.0 or not levels:
        return {"fillable": False, "vwap": None, "filled_shares": 0.0, "total_fee_usd": 0.0}
    rem = float(target_shares)
    cost = 0.0
    filled = 0.0
    total_fee = 0.0
    for px, sz in levels:
        if not (math.isfinite(px) and math.isfinite(sz) and 0.0 < px < 1.0 and sz > 0.0):
            continue
        take = min(rem, sz)
        cost += take * px
        if fee_rate > 0.0:
            total_fee += take * polymarket_v2_taker_fee_per_share(px, fee_rate, 1.0)
        filled += take
        rem -= take
        if rem <= 1e-9:
            break
    return {
        "fillable": rem <= 1e-6 and filled > 0.0,
        "vwap": round(cost / filled, 6) if filled > 0.0 else None,
        "filled_shares": round(filled, 6),
        "total_fee_usd": round(total_fee, 8),
    }


def _simulate_mm_on_series(
    series_by_key: dict[str, list[dict[str, Any]]],
    spec: ShockGatedMMSpec,
) -> dict[str, Any]:
    """Run strictly causal two-sided 0-fee MM simulation over per-market L2 series."""
    max_inv = spec.clip_shares * spec.max_inventory_clips
    cooldown_ms = int(round(spec.shock_cooldown_secs * 1000.0))

    total_quotes_posted = 0
    total_cancels_fail_closed = 0
    total_shock_triggers = 0
    bid_fills = 0
    ask_fills = 0
    round_trips = 0
    total_notional_usd = 0.0
    realized_pnl_usd = 0.0
    unclosed_illiquid_markets = 0
    markout_next_bps_list: list[float] = []
    per_market_results: list[dict[str, Any]] = []

    for mkey, pts in sorted(series_by_key.items()):
        valid_pts = [p for p in pts if not p.get("control_cancel_only") and p.get("book_valid")]
        if len(valid_pts) < 2:
            continue

        terminal_pt = pts[-1]
        terminal_tradable = (
            not bool(terminal_pt.get("control_cancel_only"))
            and bool(terminal_pt.get("book_valid"))
            and str(terminal_pt.get("phase") or "active") not in ("fail_closed_blocked", "post_game_settled")
        )
        cash_usd = 0.0
        inv_shares = 0.0
        resting_bid: dict[str, Any] | None = None
        resting_ask: dict[str, Any] | None = None
        prev_mid: float | None = None
        cooldown_until_ms = 0
        m_bid_fills = 0
        m_ask_fills = 0
        m_notional = 0.0
        # Track fills awaiting next-frame markout observation
        pending_markouts: list[tuple[str, float]] = []

        for p in pts:
            ts = int(p["ts"])
            phase = str(p.get("phase") or "active")
            is_cancel_ctrl = bool(p.get("control_cancel_only")) or not bool(p.get("book_valid"))

            if is_cancel_ctrl or phase in ("fail_closed_blocked", "post_game_settled"):
                if resting_bid is not None or resting_ask is not None:
                    total_cancels_fail_closed += int(resting_bid is not None) + int(resting_ask is not None)
                    resting_bid = None
                    resting_ask = None
                continue

            bb = float(p["best_bid"])
            ba = float(p["best_ask"])
            mid = float(p["mid"])
            spread_bps = float(p["spread_bps"])
            bids = p["bids"]
            asks = p["asks"]

            # Record next-frame markout for fills from previous frame
            if pending_markouts:
                for f_side, f_px in pending_markouts:
                    mo = ((mid - f_px) if f_side == "buy" else (f_px - mid)) * 10_000.0
                    markout_next_bps_list.append(mo)
                pending_markouts.clear()

            # 1. Causally evaluate fills on ALREADY-resting quotes BEFORE any new jump-shield cancel
            if resting_bid is not None and ts > resting_bid["posted_ts"]:
                q_px = resting_bid["px"]
                thru = round(q_px - STRICT_THROUGH_TICK, 4)
                if thru > 0.0 and ba <= thru + 1e-9 and _opposing_depth(asks, "buy", thru) >= spec.clip_shares - 1e-9:
                    cash_usd -= q_px * spec.clip_shares
                    inv_shares += spec.clip_shares
                    bid_fills += 1
                    m_bid_fills += 1
                    total_notional_usd += q_px * spec.clip_shares
                    m_notional += q_px * spec.clip_shares
                    pending_markouts.append(("buy", q_px))
                    resting_bid = None

            if resting_ask is not None and ts > resting_ask["posted_ts"]:
                q_px = resting_ask["px"]
                thru = round(q_px + STRICT_THROUGH_TICK, 4)
                if thru < 1.0 and bb >= thru - 1e-9 and _opposing_depth(bids, "sell", thru) >= spec.clip_shares - 1e-9:
                    cash_usd += q_px * spec.clip_shares
                    inv_shares -= spec.clip_shares
                    ask_fills += 1
                    m_ask_fills += 1
                    total_notional_usd += q_px * spec.clip_shares
                    m_notional += q_px * spec.clip_shares
                    pending_markouts.append(("sell", q_px))
                    resting_ask = None

            # 2. Causal Jump Shock Shield: detect sudden mid jump and enter cooldown for future frames
            if spec.jump_cancel_bps is not None and prev_mid is not None:
                d_mid_bps = abs(mid - prev_mid) * 10_000.0
                if d_mid_bps >= spec.jump_cancel_bps:
                    total_shock_triggers += 1
                    cooldown_until_ms = max(cooldown_until_ms, ts + cooldown_ms)
                    if resting_bid is not None or resting_ask is not None:
                        total_cancels_fail_closed += int(resting_bid is not None) + int(resting_ask is not None)
                        resting_bid = None
                        resting_ask = None
            prev_mid = mid

            # 3. Phase / Cooldown / Band / Spread Eligibility Gate
            phase_ok = (spec.allowed_phases is None) or (phase in spec.allowed_phases)
            regime_ok = (
                phase_ok
                and ts >= cooldown_until_ms
                and (spec.min_mid <= mid <= spec.max_mid)
                and (spread_bps <= spec.max_book_spread_bps)
            )
            if not regime_ok:
                if resting_bid is not None or resting_ask is not None:
                    resting_bid = None
                    resting_ask = None
                continue

            # 4. Avellaneda-Stoikov inventory-skewed post-only Maker quote refresh
            inv_clips = inv_shares / spec.clip_shares
            skew_prob = (spec.inventory_skew_bps_per_clip * inv_clips) / 10_000.0
            extra_half = spec.extra_half_spread_bps / 10_000.0
            res_mid = mid - skew_prob

            # Post-only bid: never crosses best_ask, respects max long inventory
            if inv_shares + spec.clip_shares <= max_inv + 1e-9:
                desired_bid = round(min(bb, res_mid - max(0.005, 0.5 * (ba - bb) + extra_half)), 2)
                if 0.02 <= desired_bid < ba - 1e-6:
                    if resting_bid is None or abs(resting_bid["px"] - desired_bid) > 1e-6:
                        resting_bid = {"px": desired_bid, "posted_ts": ts}
                        total_quotes_posted += 1
                else:
                    resting_bid = None
            else:
                resting_bid = None

            # Post-only ask: never crosses best_bid, respects max short inventory
            if inv_shares - spec.clip_shares >= -max_inv - 1e-9:
                desired_ask = round(max(ba, res_mid + max(0.005, 0.5 * (ba - bb) + extra_half)), 2)
                if bb + 1e-6 < desired_ask <= 0.98:
                    if resting_ask is None or abs(resting_ask["px"] - desired_ask) > 1e-6:
                        resting_ask = {"px": desired_ask, "posted_ts": ts}
                        total_quotes_posted += 1
                else:
                    resting_ask = None
            else:
                resting_ask = None

        # Terminal liquidation of residual inventory requires a live tradable terminal frame
        # (never falls back to stale historical books when the tape ends in fail-closed/missing state).
        m_round_trips = min(m_bid_fills, m_ask_fills)
        round_trips += m_round_trips
        m_evaluable = True
        m_pnl = cash_usd
        if abs(inv_shares) > 1e-6:
            if not terminal_tradable:
                m_evaluable = False
                unclosed_illiquid_markets += 1
            elif inv_shares > 0.0:
                walk = _walk_l2_for_shares(terminal_pt["bids"], inv_shares, fee_rate=spec.fee_rate)
                if walk["fillable"] and walk["vwap"] is not None:
                    m_pnl += walk["vwap"] * inv_shares - walk["total_fee_usd"]
                else:
                    m_evaluable = False
                    unclosed_illiquid_markets += 1
            else:
                need = abs(inv_shares)
                walk = _walk_l2_for_shares(terminal_pt["asks"], need, fee_rate=spec.fee_rate)
                if walk["fillable"] and walk["vwap"] is not None:
                    m_pnl -= walk["vwap"] * need + walk["total_fee_usd"]
                else:
                    m_evaluable = False
                    unclosed_illiquid_markets += 1

        if m_evaluable:
            realized_pnl_usd += m_pnl
        if m_bid_fills + m_ask_fills > 0:
            per_market_results.append({
                "market_key": mkey,
                "bid_fills": m_bid_fills,
                "ask_fills": m_ask_fills,
                "round_trips": m_round_trips,
                "terminal_inv_shares": round(inv_shares, 2),
                "notional_usd": round(m_notional, 2),
                "net_pnl_usd": round(m_pnl, 4) if m_evaluable else None,
                "evaluable": m_evaluable,
            })

    total_fills = bid_fills + ask_fills
    evaluable = unclosed_illiquid_markets == 0
    pnl_bps_on_notional = (
        round((realized_pnl_usd / total_notional_usd) * 10_000.0, 2)
        if (evaluable and total_notional_usd > 0.0)
        else None
    )
    mean_markout_bps = (
        round(sum(markout_next_bps_list) / len(markout_next_bps_list), 2)
        if markout_next_bps_list
        else None
    )
    if not evaluable:
        verdict = "UNEVALUABLE_ILLIQUID_TERMINAL"
    elif total_fills < 15:
        verdict = "INSUFFICIENT_SAMPLES"
    elif realized_pnl_usd > 0.0 and round_trips >= 5:
        verdict = "SHADOW_CANDIDATE_POSITIVE_MM"
    else:
        verdict = "NO_PROMOTION_ADVERSE_SELECTION_OR_NEGATIVE"

    return {
        "executable": False,
        "verdict": verdict,
        "quotes_posted": total_quotes_posted,
        "cancels_fail_closed": total_cancels_fail_closed,
        "shock_triggers": total_shock_triggers,
        "bid_fills": bid_fills,
        "ask_fills": ask_fills,
        "total_fills": total_fills,
        "round_trips_completed": round_trips,
        "total_notional_usd": round(total_notional_usd, 2),
        "unclosed_illiquid_markets": unclosed_illiquid_markets,
        "net_pnl_usd": round(realized_pnl_usd, 4) if evaluable else None,
        "net_pnl_bps_on_notional": pnl_bps_on_notional,
        "mean_next_frame_markout_bps": mean_markout_bps,
        "per_market_results": per_market_results[:20],
    }


def _parse_nba_levels(raw: list[dict[str, Any]] | None, *, reverse: bool) -> list[tuple[float, float]]:
    out = []
    for lvl in raw or []:
        if not isinstance(lvl, dict):
            continue
        px, sz = lvl.get("price"), lvl.get("size_shares")
        if isinstance(px, (int, float)) and isinstance(sz, (int, float)) and 0.0 < px < 1.0 and sz > 0.0:
            out.append((float(px), float(sz)))
    out.sort(key=lambda x: x[0], reverse=reverse)
    return out


def replay_nba_tape_mm(
    tape_path: str | Path,
    *,
    clip_shares: float = 25.0,
    jump_cancel_bps: float = 250.0,
) -> dict[str, Any]:
    """Paired A/B replay of Dead-Ball/Shock-Gated AS Market Maker vs Ungated Naive MM on NBA L2 tape."""
    frames = load_verified_nba_l2_tape(tape_path)
    series: dict[str, list[dict[str, Any]]] = defaultdict(list)

    for rec in frames:
        ts = int(rec["captured_utc_ms"])
        if rec.get("acquisition_error"):
            for slug in list(series.keys()):
                series[slug].append({"ts": ts, "phase": "fail_closed_blocked", "control_cancel_only": True, "book_valid": False})
            continue
        seen: set[str] = set()
        for g in rec.get("games") or []:
            slug = str(g.get("poly_slug") or "")
            if not slug:
                continue
            seen.add(slug)
            phase = str(g.get("phase") or "unknown")
            aw = g.get("away_l2")
            bb = aw.get("best_bid") if isinstance(aw, dict) else None
            ba = aw.get("best_ask") if isinstance(aw, dict) else None
            mid = aw.get("mid_price") if isinstance(aw, dict) else None
            valid = (
                isinstance(aw, dict)
                and not aw.get("crossed")
                and isinstance(bb, (int, float))
                and isinstance(ba, (int, float))
                and isinstance(mid, (int, float))
                and 0.0 < bb < ba < 1.0
            )
            if not valid or phase == "fail_closed_blocked":
                series[slug].append({"ts": ts, "phase": phase, "control_cancel_only": True, "book_valid": False})
                continue
            series[slug].append({
                "ts": ts,
                "phase": phase,
                "control_cancel_only": False,
                "book_valid": True,
                "best_bid": float(bb),
                "best_ask": float(ba),
                "mid": float(mid),
                "spread_bps": float(aw.get("spread_bps") or round((ba - bb) * 10_000.0, 2)),
                "bids": _parse_nba_levels(aw.get("bids"), reverse=True),
                "asks": _parse_nba_levels(aw.get("asks"), reverse=False),
            })
        for slug in list(series.keys()):
            if slug not in seen:
                series[slug].append({"ts": ts, "phase": "fail_closed_blocked", "control_cancel_only": True, "book_valid": False})

    gated_deadball = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=50.0,
            jump_cancel_bps=jump_cancel_bps,
            allowed_phases=("in_play_dead_ball_intermission",),
        ),
    )
    gated_inplay_shield = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=50.0,
            jump_cancel_bps=jump_cancel_bps,
            allowed_phases=("in_play_dead_ball_intermission", "in_play_live_active"),
        ),
    )
    as_skew_no_shield = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=50.0,
            jump_cancel_bps=None,
            allowed_phases=("in_play_dead_ball_intermission", "in_play_live_active"),
        ),
    )
    ungated_control = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=0.0,
            jump_cancel_bps=None,
            allowed_phases=("in_play_dead_ball_intermission", "in_play_live_active"),
        ),
    )
    shield_delta_usd = (
        round(gated_inplay_shield["net_pnl_usd"] - as_skew_no_shield["net_pnl_usd"], 4)
        if (gated_inplay_shield["net_pnl_usd"] is not None and as_skew_no_shield["net_pnl_usd"] is not None)
        else None
    )
    combined_delta_usd = (
        round(gated_inplay_shield["net_pnl_usd"] - ungated_control["net_pnl_usd"], 4)
        if (gated_inplay_shield["net_pnl_usd"] is not None and ungated_control["net_pnl_usd"] is not None)
        else None
    )
    return {
        "schema_version": SHOCK_GATED_MM_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "tape_type": "nba_l2_inplay_tape",
        "tape_path": str(tape_path),
        "verified_frame_count": len(frames),
        "markets_observed": len(series),
        "arms": {
            "deadball_only_as_mm": gated_deadball,
            "inplay_shock_shield_as_mm": gated_inplay_shield,
            "as_skew_no_shield_control": as_skew_no_shield,
            "ungated_naive_mm_control": ungated_control,
        },
        "shock_shield_net_pnl_delta_usd": shield_delta_usd,
        "combined_vs_naive_net_pnl_delta_usd": combined_delta_usd,
    }


def _parse_comb_levels(raw: list[Any] | None, *, reverse: bool) -> list[tuple[float, float]]:
    out = []
    for lvl in raw or []:
        if isinstance(lvl, (list, tuple)) and len(lvl) >= 2:
            px, sz = float(lvl[0]), float(lvl[1])
        elif isinstance(lvl, dict):
            px, sz = float(lvl.get("price", 0.0)), float(lvl.get("size", 0.0))
        else:
            continue
        if 0.0 < px < 1.0 and sz > 0.0:
            out.append((px, sz))
    out.sort(key=lambda x: x[0], reverse=reverse)
    return out


def replay_combinatorial_tape_mm(
    snapshots_path: str | Path,
    *,
    clip_shares: float = 25.0,
    jump_cancel_bps: float = 150.0,
    max_frames: int | None = None,
) -> dict[str, Any]:
    """Paired A/B replay of Shock-Gated AS Market Maker vs Ungated Naive MM on combinatorial L2 snapshots."""
    p = Path(snapshots_path)
    if not p.exists():
        raise FileNotFoundError(f"Combinatorial snapshots not found: {p}")

    series: dict[str, list[dict[str, Any]]] = defaultdict(list)
    frame_count = 0
    prev_ts = -1

    with p.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            ln = raw.strip()
            if not ln:
                continue
            frame_count += 1
            if max_frames is not None and frame_count > max_frames:
                frame_count -= 1
                break
            rec = json.loads(ln)
            ts_raw = rec.get("captured_utc_ms")
            if ts_raw is None:
                ts_raw = rec.get("timestamp_ms")
            if not isinstance(ts_raw, (int, float)) or isinstance(ts_raw, bool) or int(ts_raw) <= 0:
                raise ValueError(f"Line {line_no}: missing or non-positive snapshot timestamp")
            ts = int(ts_raw)
            if ts < prev_ts:
                raise ValueError(
                    f"Line {line_no}: non-monotonic snapshot timestamp ({ts} < {prev_ts}); refusing out-of-order PIT replay"
                )
            prev_ts = ts
            books: dict[str, dict[str, Any]] = {}
            raw_books = rec.get("l2_books") or rec.get("books")
            if isinstance(raw_books, dict):
                for tid, bk in raw_books.items():
                    if isinstance(bk, dict):
                        books[str(tid)] = bk
            # Also extract production `monday.polymarket_combinatorial_l2.v1` schema legs
            for pair in rec.get("implication_pairs") or []:
                if not isinstance(pair, dict):
                    continue
                for side_key in ("child_market", "parent_market"):
                    leg = pair.get(side_key)
                    if isinstance(leg, dict):
                        lid = str(leg.get("market_id") or leg.get("yes_token_id") or "")
                        if lid and lid not in books:
                            books[lid] = {"bids": leg.get("top_bids"), "asks": leg.get("top_asks")}
            for basket in rec.get("negrisk_baskets") or []:
                if not isinstance(basket, dict):
                    continue
                for leg in basket.get("legs") or []:
                    if isinstance(leg, dict):
                        lid = str(leg.get("market_id") or leg.get("yes_token_id") or "")
                        if lid and lid not in books:
                            books[lid] = {"bids": leg.get("top_bids"), "asks": leg.get("top_asks")}
            if not books:
                for mk in list(series.keys()):
                    series[mk].append({"ts": ts, "phase": "fail_closed_blocked", "control_cancel_only": True, "book_valid": False})
                continue
            seen: set[str] = set()
            for tid, bk in books.items():
                if not isinstance(bk, dict):
                    continue
                seen.add(tid)
                bids = _parse_comb_levels(bk.get("bids"), reverse=True)
                asks = _parse_comb_levels(bk.get("asks"), reverse=False)
                if not bids or not asks or not (0.0 < bids[0][0] < asks[0][0] < 1.0):
                    series[tid].append({"ts": ts, "phase": "fail_closed_blocked", "control_cancel_only": True, "book_valid": False})
                    continue
                bb, ba = bids[0][0], asks[0][0]
                mid = round(0.5 * (bb + ba), 6)
                series[tid].append({
                    "ts": ts,
                    "phase": "active",
                    "control_cancel_only": False,
                    "book_valid": True,
                    "best_bid": bb,
                    "best_ask": ba,
                    "mid": mid,
                    "spread_bps": round((ba - bb) * 10_000.0, 2),
                    "bids": bids,
                    "asks": asks,
                })
            for mk in list(series.keys()):
                if mk not in seen:
                    series[mk].append({"ts": ts, "phase": "fail_closed_blocked", "control_cancel_only": True, "book_valid": False})

    gated = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=50.0,
            jump_cancel_bps=jump_cancel_bps,
        ),
    )
    as_skew_no_shield = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=50.0,
            jump_cancel_bps=None,
        ),
    )
    ungated = _simulate_mm_on_series(
        series,
        ShockGatedMMSpec(
            clip_shares=clip_shares,
            inventory_skew_bps_per_clip=0.0,
            jump_cancel_bps=None,
        ),
    )
    shield_delta_usd = (
        round(gated["net_pnl_usd"] - as_skew_no_shield["net_pnl_usd"], 4)
        if (gated["net_pnl_usd"] is not None and as_skew_no_shield["net_pnl_usd"] is not None)
        else None
    )
    combined_delta_usd = (
        round(gated["net_pnl_usd"] - ungated["net_pnl_usd"], 4)
        if (gated["net_pnl_usd"] is not None and ungated["net_pnl_usd"] is not None)
        else None
    )
    return {
        "schema_version": SHOCK_GATED_MM_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "tape_type": "combinatorial_l2_snapshots",
        "tape_path": str(snapshots_path),
        "frames_processed": frame_count,
        "markets_observed": len(series),
        "arms": {
            "shock_shield_as_mm": gated,
            "as_skew_no_shield_control": as_skew_no_shield,
            "ungated_naive_mm_control": ungated,
        },
        "shock_shield_net_pnl_delta_usd": shield_delta_usd,
        "combined_vs_naive_net_pnl_delta_usd": combined_delta_usd,
    }
