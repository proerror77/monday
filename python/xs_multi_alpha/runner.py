"""CLI entrypoint for standalone xs_multi_alpha Shadow / gated LiveSmall runtime.

Usage examples:
  python3 -m python.xs_multi_alpha.runner verify-spec --profile main_b_allweather_4f
  python3 -m python.xs_multi_alpha.runner rebalance --state-dir /tmp/xs_shadow --nav-usd 5000
  python3 -m python.xs_multi_alpha.runner monitor   --state-dir /tmp/xs_shadow
  python3 -m python.xs_multi_alpha.runner status    --state-dir /tmp/xs_shadow
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import sys
from dataclasses import asdict
from typing import Dict, Optional

from .bybit_exec import (
    BybitV5LiveSmallBroker,
    ShadowBroker,
    append_jsonl,
    atomic_write_json,
    build_rebalance_intents,
)
from .market_data import (
    LiveMarketSnapshot,
    fetch_bybit_instruments_and_bbo,
    fetch_live_market_snapshot,
)
from .risk import (
    ExecutionMode,
    LiveSmallEnvelope,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from .signals import compute_target_weights
from .spec import (
    BYBIT_SYMBOL_MAP,
    CANON_40_SYMBOLS,
    DEFAULT_RISK_LIMITS,
    SPEC_VERSION,
    StrategyProfile,
    build_frozen_spec,
    spec_sha256,
)


def _state_paths(state_dir: str) -> tuple[str, str]:
    return os.path.join(state_dir, "state.json"), os.path.join(state_dir, "ledger.jsonl")


def load_or_init_state(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    initial_nav_usd: float,
) -> RuntimeState:
    state_path, _ = _state_paths(state_dir)
    if os.path.exists(state_path):
        with open(state_path, "r", encoding="utf-8") as f:
            st = RuntimeState.from_dict(json.load(f))
        if st.mode != mode.value:
            raise RiskRejectionError(
                f"state mode mismatch ({st.mode} != {mode.value}); use a separate --state-dir"
            )
        if st.profile != profile.value:
            raise RiskRejectionError(
                f"state profile mismatch ({st.profile} != {profile.value}); use a separate --state-dir"
            )
        return st
    return RuntimeState(
        mode=mode.value,
        profile=profile.value,
        equity_usd=initial_nav_usd,
        peak_equity_usd=initial_nav_usd,
        day_peak_equity_usd=initial_nav_usd,
    )


def run_rebalance_cycle(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    initial_nav_usd: float,
    snapshot: Optional[LiveMarketSnapshot] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    force_same_day: bool = False,
    now_utc: Optional[datetime.datetime] = None,
) -> dict:
    """Execute one fail-closed daily rebalance cycle and emit durable audit receipt."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    state_path, ledger_path = _state_paths(state_dir)
    state = load_or_init_state(state_dir, mode, profile, initial_nav_usd)

    guard = RiskGuard(
        mode=mode,
        profile=profile,
        limits=DEFAULT_RISK_LIMITS,
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )
    guard.validate_activation(now, state.equity_usd)
    if state.paused:
        raise RiskRejectionError(
            f"runtime paused ({state.pause_reason}); manual review and reset required"
        )

    snap = snapshot or fetch_live_market_snapshot(now_utc=now)
    data_age_sec = max(0.0, (now - snap.fetched_at_utc).total_seconds())
    snap_day_utc = datetime.datetime.fromtimestamp(
        snap.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%d")

    if state.last_rebalance_day_utc == snap_day_utc and not force_same_day:
        if mode == ExecutionMode.SHADOW:
            # Mark-to-market live prices only (never re-accrue 24h funding on same-day skip).
            ShadowBroker().mark_to_market(state, snap.live_bbo, funding_rates_since_last=None)
        receipt = {
            "event": "rebalance_skipped_idempotent",
            "timestamp_utc": now.isoformat(),
            "signal_day_utc": snap_day_utc,
            "mode": mode.value,
            "profile": profile.value,
            "spec_sha256": spec_sha256(profile),
            "equity_usd": round(state.equity_usd, 4),
        }
        append_jsonl(ledger_path, receipt)
        return receipt

    live_broker: Optional[BybitV5LiveSmallBroker] = None
    if mode == ExecutionMode.LIVE_SMALL:
        live_broker = BybitV5LiveSmallBroker(guard)
        canon_by_bb = {v: k for k, v in BYBIT_SYMBOL_MAP.items()}
        live_eq, live_pos = live_broker.fetch_account_equity_and_positions(canon_by_bb)
        state.equity_usd = live_eq
        state.positions = live_pos
        if live_eq > state.peak_equity_usd:
            state.peak_equity_usd = live_eq
        guard.validate_activation(now, state.equity_usd)
    else:
        shadow_broker = ShadowBroker()
        apply_funding = (
            snap.recent_funding_24h
            if (state.last_rebalance_day_utc is not None and state.last_rebalance_day_utc != snap_day_utc)
            else None
        )
        shadow_broker.mark_to_market(state, snap.live_bbo, apply_funding)

    # Current live weights relative to equity
    prev_live_w: Optional[Dict[str, float]] = None
    if state.positions and state.equity_usd > 0.0:
        prev_live_w = {
            s: (p.qty * p.last_mark_price) / state.equity_usd
            for s, p in state.positions.items()
            if abs(p.qty) > 1e-12
        }

    sig_res = compute_target_weights(
        series_by_symbol=snap.series_by_symbol,
        profile=profile,
        prev_ema_weights_a=state.ema_weights_a or None,
        prev_ema_weights_tsmom=state.ema_weights_tsmom or None,
        prev_live_weights=prev_live_w,
        apply_deadband=(prev_live_w is not None),
        limits=DEFAULT_RISK_LIMITS,
    )

    intents = build_rebalance_intents(
        target_weights=sig_res.target_weights,
        state=state,
        live_bbo=snap.live_bbo,
        instruments=snap.instruments,
        bybit_map=BYBIT_SYMBOL_MAP,
    )

    guard.validate_rebalance_batch(
        state=state,
        target_weights=sig_res.target_weights,
        intents=intents,
        data_age_sec=data_age_sec,
        valid_symbol_count=sig_res.valid_symbol_count,
        now_utc=now,
    )

    if mode == ExecutionMode.LIVE_SMALL:
        assert live_broker is not None
        fills = live_broker.submit_orders(intents, snap.instruments, now, state.equity_usd)
    else:
        fills = ShadowBroker().execute_intents(state, intents, now, reset_day_refs=True)

    state.ema_weights_a = dict(sig_res.ema_weights_a)
    state.ema_weights_tsmom = dict(sig_res.ema_weights_tsmom)
    state.last_rebalance_day_utc = sig_res.signal_day_utc
    atomic_write_json(state_path, state.to_dict())

    long_gross = sum(w for w in sig_res.target_weights.values() if w > 0.0)
    short_gross = sum(-w for w in sig_res.target_weights.values() if w < 0.0)
    turnover_one_way = sum(f.notional_usd for f in fills) / max(2.0 * state.equity_usd, 1e-9)

    top_longs = sorted(
        ((s, w) for s, w in sig_res.target_weights.items() if w > 0.0),
        key=lambda x: x[1],
        reverse=True,
    )[:5]
    top_shorts = sorted(
        ((s, w) for s, w in sig_res.target_weights.items() if w < 0.0),
        key=lambda x: x[1],
    )[:5]

    receipt = {
        "event": "rebalance_executed",
        "timestamp_utc": now.isoformat(),
        "mode": mode.value,
        "profile": profile.value,
        "spec_version": SPEC_VERSION,
        "spec_sha256": spec_sha256(profile),
        "signal_day_utc": sig_res.signal_day_utc,
        "valid_symbols": sig_res.valid_symbol_count,
        "equity_usd": round(state.equity_usd, 4),
        "target_long_gross": round(long_gross, 4),
        "target_short_gross": round(short_gross, 4),
        "target_net_exposure": round(long_gross - short_gross, 4),
        "orders_submitted": len(fills),
        "turnover_one_way": round(turnover_one_way, 4),
        "fees_usd_cycle": round(sum(f.fee_usd for f in fills), 4),
        "top_longs": [(s, round(w, 4)) for s, w in top_longs],
        "top_shorts": [(s, round(w, 4)) for s, w in top_shorts],
        "fills": [asdict(f) for f in fills],
    }
    append_jsonl(ledger_path, receipt)
    return receipt


def run_monitor_cycle(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    live_bbo: Optional[Dict[str, tuple[float, float]]] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    now_utc: Optional[datetime.datetime] = None,
) -> dict:
    """Run intraday sentinel: enforce 25% coin stop, -5% halve breaker, and -10% kill-switch."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    state_path, ledger_path = _state_paths(state_dir)
    if not os.path.exists(state_path):
        raise RiskRejectionError(f"no state file found at {state_path}; run rebalance first")
    with open(state_path, "r", encoding="utf-8") as f:
        state = RuntimeState.from_dict(json.load(f))
    if state.mode != mode.value:
        raise RiskRejectionError(f"state mode mismatch ({state.mode} != {mode.value})")
    if state.profile != profile.value:
        raise RiskRejectionError(f"state profile mismatch ({state.profile} != {profile.value})")

    guard = RiskGuard(
        mode=mode,
        profile=profile,
        limits=DEFAULT_RISK_LIMITS,
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )
    live_broker: Optional[BybitV5LiveSmallBroker] = None
    if mode == ExecutionMode.LIVE_SMALL:
        guard.validate_activation(now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True)
        live_broker = BybitV5LiveSmallBroker(guard)
        canon_by_bb = {v: k for k, v in BYBIT_SYMBOL_MAP.items()}
        live_eq, live_pos = live_broker.fetch_account_equity_and_positions(canon_by_bb)
        prev_positions = state.positions
        for sym, pos in live_pos.items():
            if sym in prev_positions:
                pos.day_ref_price = prev_positions[sym].day_ref_price
                pos.stopped_today = prev_positions[sym].stopped_today
        state.equity_usd = live_eq
        state.positions = live_pos
        if live_eq > state.peak_equity_usd:
            state.peak_equity_usd = live_eq
        if live_eq > state.day_peak_equity_usd:
            state.day_peak_equity_usd = live_eq

    instruments, fetched_bbo = (
        ({}, live_bbo)
        if live_bbo is not None
        else fetch_bybit_instruments_and_bbo(CANON_40_SYMBOLS, BYBIT_SYMBOL_MAP)
    )
    decision = guard.evaluate_intraday_risk(state, fetched_bbo)

    fills = []
    if decision.reduce_only_intents:
        if mode == ExecutionMode.LIVE_SMALL:
            assert live_broker is not None
            if not instruments:
                instruments, _ = fetch_bybit_instruments_and_bbo(CANON_40_SYMBOLS, BYBIT_SYMBOL_MAP)
            fills = live_broker.submit_orders(
                decision.reduce_only_intents, instruments, now, decision.equity_usd
            )
            for sym in decision.triggered_symbols:
                if decision.action == "single_coin_stop" and sym in state.positions:
                    state.positions[sym].stopped_today = True
        else:
            sb = ShadowBroker()
            sb.mark_to_market(state, fetched_bbo)
            fills = sb.execute_intents(state, decision.reduce_only_intents, now, reset_day_refs=False)
        if decision.action == "emergency_halve":
            state.halved_today = True
    else:
        if mode == ExecutionMode.SHADOW:
            ShadowBroker().mark_to_market(state, fetched_bbo)

    if decision.latch_pause:
        state.paused = True
        state.pause_reason = decision.pause_reason

    atomic_write_json(state_path, state.to_dict())
    receipt = {
        "event": "intraday_monitor",
        "timestamp_utc": now.isoformat(),
        "mode": mode.value,
        "profile": profile.value,
        "action": decision.action,
        "equity_usd": round(state.equity_usd, 4),
        "intraday_dd_pct": round(decision.intraday_dd_pct * 100.0, 4),
        "paused": state.paused,
        "pause_reason": state.pause_reason,
        "triggered_symbols": list(decision.triggered_symbols),
        "orders_submitted": len(fills),
    }
    append_jsonl(ledger_path, receipt)
    return receipt


def _build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Monday xs_multi_alpha Shadow / LiveSmall runner")
    p.add_argument("command", choices=["verify-spec", "rebalance", "monitor", "status"])
    p.add_argument(
        "--mode",
        choices=[m.value for m in ExecutionMode],
        default=ExecutionMode.SHADOW.value,
        help="Execution mode (default: shadow; live_small requires envelope + confirm flag)",
    )
    p.add_argument(
        "--profile",
        choices=[pr.value for pr in StrategyProfile],
        default=StrategyProfile.MAIN_B_ALLWEATHER_4F.value,
    )
    p.add_argument("--state-dir", default="/tmp/monday_xs_multi_alpha_shadow")
    p.add_argument("--nav-usd", type=float, default=5000.0)
    p.add_argument("--envelope", default=None, help="Path to LiveSmallEnvelope JSON")
    p.add_argument("--confirm-live-small", action="store_true")
    p.add_argument("--force-same-day", action="store_true")
    return p


def main(argv: Optional[list[str]] = None) -> int:
    args = _build_parser().parse_args(argv)
    mode = ExecutionMode(args.mode)
    profile = StrategyProfile(args.profile)

    if args.command == "verify-spec":
        out = {
            "spec_version": SPEC_VERSION,
            "profile": profile.value,
            "spec_sha256": spec_sha256(profile),
            "spec": build_frozen_spec(profile),
        }
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0

    if args.command == "status":
        state_path, ledger_path = _state_paths(args.state_dir)
        if not os.path.exists(state_path):
            print(json.dumps({"status": "uninitialized", "state_dir": args.state_dir}, indent=2))
            return 0
        with open(state_path, "r", encoding="utf-8") as f:
            st = json.load(f)
        last_rec = None
        if os.path.exists(ledger_path):
            with open(ledger_path, "r", encoding="utf-8") as f:
                lines = [ln.strip() for ln in f if ln.strip()]
            if lines:
                last_rec = json.loads(lines[-1])
        pos_cnt = sum(1 for v in st.get("positions", {}).values() if abs(v.get("qty", 0.0)) > 1e-12)
        summary = {
            "mode": st.get("mode"),
            "profile": st.get("profile"),
            "equity_usd": round(float(st.get("equity_usd", 0.0)), 4),
            "peak_equity_usd": round(float(st.get("peak_equity_usd", 0.0)), 4),
            "paused": st.get("paused"),
            "pause_reason": st.get("pause_reason"),
            "last_rebalance_day_utc": st.get("last_rebalance_day_utc"),
            "open_positions": pos_cnt,
            "cumulative_funding_usd": round(float(st.get("cumulative_funding_usd", 0.0)), 4),
            "cumulative_fees_usd": round(float(st.get("cumulative_fees_usd", 0.0)), 4),
            "last_ledger_event": last_rec,
        }
        print(json.dumps(summary, indent=2, sort_keys=True))
        return 0

    env_obj = LiveSmallEnvelope.from_file(args.envelope) if args.envelope else None
    try:
        if args.command == "rebalance":
            res = run_rebalance_cycle(
                state_dir=args.state_dir,
                mode=mode,
                profile=profile,
                initial_nav_usd=args.nav_usd,
                envelope=env_obj,
                confirm_live_small=args.confirm_live_small,
                force_same_day=args.force_same_day,
            )
        else:
            res = run_monitor_cycle(
                state_dir=args.state_dir,
                mode=mode,
                profile=profile,
                envelope=env_obj,
                confirm_live_small=args.confirm_live_small,
            )
        print(json.dumps(res, indent=2, sort_keys=True))
        return 0
    except RiskRejectionError as exc:
        print(json.dumps({"event": "rejected_fail_closed", "error": str(exc)}, indent=2), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
