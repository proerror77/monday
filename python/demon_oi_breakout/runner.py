"""CLI entrypoint for standalone Engine 3A demon_oi_breakout Shadow / gated LiveSmall runtime.

Usage examples:
  python3 -m python.demon_oi_breakout.runner verify-spec --profile demon_oi_breakout_v1
  python3 -m python.demon_oi_breakout.runner scan    --state-dir /tmp/demon_shadow --nav-usd 5000
  python3 -m python.demon_oi_breakout.runner monitor --state-dir /tmp/demon_shadow
  python3 -m python.demon_oi_breakout.runner status  --state-dir /tmp/demon_shadow
"""

from __future__ import annotations

import argparse
import contextlib
import datetime
import fcntl
import json
import math
import os
import sys
from dataclasses import asdict
from typing import Dict, Iterator, List, Mapping, Optional, Tuple

from .bybit_exec import (
    BybitV5LiveSmallBroker,
    ShadowBroker,
    TradeReceipt,
    append_jsonl,
    atomic_write_json,
    round_qty_down,
)
from .market_data import (
    ONE_H_MS,
    InstrumentMeta,
    ScanMarketSnapshot,
    compute_last_closed_4h_bar_open_ms,
    fetch_4h_scan_snapshot,
    fetch_closed_1h_bars_since,
    fetch_funding_between,
    fetch_instruments_and_bbo,
)
from .risk import (
    EntryOrderIntent,
    ExecutionMode,
    LiveSmallEnvelope,
    OpenPosition,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
    evaluate_position_exit,
)
from .signals import evaluate_4h_breakout_scan
from .spec import (
    SPEC_VERSION,
    StrategyProfile,
    build_frozen_spec,
    params_for_profile,
    risk_limits_for_profile,
    spec_sha256,
)


def _state_paths(state_dir: str) -> Tuple[str, str]:
    return os.path.join(state_dir, "state.json"), os.path.join(state_dir, "ledger.jsonl")


@contextlib.contextmanager
def _state_dir_lock(state_dir: str) -> Iterator[None]:
    os.makedirs(state_dir, exist_ok=True)
    lock_path = os.path.join(state_dir, ".runtime.lock")
    with open(lock_path, "a+", encoding="utf-8") as lock_file:
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def load_or_init_state(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    initial_nav_usd: float,
    now_utc: datetime.datetime,
) -> RuntimeState:
    state_path, _ = _state_paths(state_dir)
    if os.path.exists(state_path):
        with open(state_path, "r", encoding="utf-8") as f:
            st = RuntimeState.from_dict(json.load(f))
        if st.mode != mode.value:
            raise RiskRejectionError(f"state mode mismatch ({st.mode} != {mode.value})")
        if st.profile != profile.value:
            raise RiskRejectionError(f"state profile mismatch ({st.profile} != {profile.value})")
        return st
    return RuntimeState(
        mode=mode.value,
        profile=profile.value,
        equity_usd=initial_nav_usd,
        peak_equity_usd=initial_nav_usd,
        day_utc=now_utc.strftime("%Y-%m-%d"),
        day_start_equity_usd=initial_nav_usd,
    )


def _roll_utc_day_if_needed(state: RuntimeState, now_utc: datetime.datetime) -> None:
    cur_day = now_utc.strftime("%Y-%m-%d")
    if state.day_utc != cur_day:
        state.day_utc = cur_day
        state.day_start_equity_usd = state.equity_usd
        state.day_new_entry_halted = False
        state.day_halt_reason = None


def _prune_expired_cooldowns(state: RuntimeState, now_ms: int) -> None:
    state.symbol_cooldown_until_ms = {
        s: ts for s, ts in state.symbol_cooldown_until_ms.items() if ts > now_ms
    }


def _sync_live_account_and_positions(
    state: RuntimeState,
    broker: BybitV5LiveSmallBroker,
    params: object,
    now_ms: int,
    *,
    reject_unmanaged: bool,
) -> None:
    """Reconcile live UTA equity and exchange positions BEFORE any risk or order calculation."""
    live_eq, live_pos = broker.fetch_equity_and_positions()
    if not state.live_initialized:
        state.equity_usd = live_eq
        state.peak_equity_usd = live_eq
        state.day_start_equity_usd = live_eq
        state.live_initialized = True
    else:
        state.equity_usd = live_eq
        if live_eq > state.peak_equity_usd:
            state.peak_equity_usd = live_eq

    # Check for unmanaged or short exchange positions
    unmanaged = [s for s, (sq, _, _) in live_pos.items() if (s not in state.positions) or (sq <= 0.0)]
    if reject_unmanaged and unmanaged:
        raise RiskRejectionError(
            f"unmanaged or short open position(s) on LiveSmall account: {sorted(unmanaged)}; "
            "close or reconcile before opening new entries"
        )

    # Prune locally tracked positions that already closed on exchange (e.g. exchange SL filled)
    for sym in list(state.positions.keys()):
        if sym not in live_pos or live_pos[sym][0] <= 0.0:
            state.positions.pop(sym, None)
            state.symbol_cooldown_until_ms[sym] = now_ms + int(getattr(params, "symbol_cooldown_hours", 24)) * ONE_H_MS

    # Update live qty/mark on tracked positions; in monitor mode also track any unexpected open long for risk exits
    next_full_hour_ms = ((now_ms // ONE_H_MS) + 1) * ONE_H_MS
    for sym, (sq, avg_px, mark_px) in live_pos.items():
        if sq <= 0.0:
            continue
        if sym in state.positions:
            pos = state.positions[sym]
            pos.qty = sq
            pos.last_mark_price = mark_px
            if mark_px > pos.peak_price:
                pos.peak_price = mark_px
        else:
            state.positions[sym] = OpenPosition(
                symbol=sym,
                bybit_symbol=sym,
                qty=sq,
                entry_price=avg_px,
                peak_price=max(avg_px, mark_px),
                sl_price=avg_px * (1.0 - float(getattr(params, "hard_sl_pct", 0.10))),
                last_mark_price=mark_px,
                opened_at_ms=now_ms,
                deadline_ms=now_ms + int(getattr(params, "max_hold_hours", 168)) * ONE_H_MS,
                last_peak_check_ms=next_full_hour_ms,
                last_funding_settled_ms=now_ms,
            )


def _check_portfolio_halts(state: RuntimeState, guard: RiskGuard) -> bool:
    """Update daily halt / emergency DD pause flags; return True if emergency flatten is required."""
    if state.day_start_equity_usd > 0.0:
        day_loss_pct = (state.day_start_equity_usd - state.equity_usd) / state.day_start_equity_usd
        if day_loss_pct >= guard.limits.daily_halt_loss_pct and not state.day_new_entry_halted:
            state.day_new_entry_halted = True
            state.day_halt_reason = (
                f"daily_loss_{day_loss_pct*100:.2f}pct_exceeded_{guard.limits.daily_halt_loss_pct*100:.1f}pct"
            )
    peak = max(state.peak_equity_usd, state.equity_usd, 1e-9)
    dd_pct = max(0.0, 1.0 - state.equity_usd / peak)
    if dd_pct >= guard.limits.emergency_dd_pause_pct:
        state.paused = True
        state.pause_reason = (
            f"portfolio_dd_{dd_pct*100:.2f}pct_exceeded_{guard.limits.emergency_dd_pause_pct*100:.1f}pct"
        )
        return True
    return False


def run_scan_cycle(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    initial_nav_usd: float,
    snapshot: Optional[ScanMarketSnapshot] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    force_same_bar: bool = False,
    now_utc: Optional[datetime.datetime] = None,
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
) -> dict:
    """Execute one strictly causal closed-4h demon-coin OI breakout scan and open eligible slots."""
    start_now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    state_path, ledger_path = _state_paths(state_dir)
    params = params_for_profile(profile)
    guard = RiskGuard(
        mode=mode,
        profile=profile,
        limits=risk_limits_for_profile(profile),
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )

    with _state_dir_lock(state_dir):
        pre_state = load_or_init_state(state_dir, mode, profile, initial_nav_usd, start_now)
        guard.validate_activation(
            start_now,
            pre_state.equity_usd,
            allow_nav_above_cap_for_reduce_only=(mode == ExecutionMode.LIVE_SMALL),
        )
        if pre_state.paused:
            raise RiskRejectionError(
                f"runtime paused ({pre_state.pause_reason}); manual review required"
            )
        expected_bar_ms = compute_last_closed_4h_bar_open_ms(start_now)
        if (
            snapshot is None
            and pre_state.last_scan_bar_ms == expected_bar_ms
            and not force_same_bar
        ):
            receipt = {
                "event": "scan_skipped_idempotent",
                "timestamp_utc": start_now.isoformat(),
                "bar_ts_ms": expected_bar_ms,
                "mode": mode.value,
                "profile": profile.value,
                "spec_sha256": spec_sha256(profile),
                "equity_usd": round(pre_state.equity_usd, 4),
                "open_positions_count": len(pre_state.positions),
            }
            append_jsonl(ledger_path, receipt)
            return receipt
        held_syms_pre = tuple(pre_state.positions.keys())

    # Fetch 4h scan data outside lock so 15m monitor is never blocked.
    snap = snapshot or fetch_4h_scan_snapshot(now_utc=start_now, extra_symbols=held_syms_pre)

    with _state_dir_lock(state_dir):
        state = load_or_init_state(state_dir, mode, profile, initial_nav_usd, start_now)
        if state.paused:
            raise RiskRejectionError(
                f"runtime paused ({state.pause_reason}); manual review required"
            )
        eval_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
        eval_now_ms = int(eval_now.timestamp() * 1000)
        _roll_utc_day_if_needed(state, eval_now)
        _prune_expired_cooldowns(state, eval_now_ms)

        if state.last_scan_bar_ms == snap.last_closed_4h_bar_ms and not force_same_bar:
            receipt = {
                "event": "scan_skipped_idempotent",
                "timestamp_utc": eval_now.isoformat(),
                "bar_ts_ms": snap.last_closed_4h_bar_ms,
                "mode": mode.value,
                "profile": profile.value,
                "spec_sha256": spec_sha256(profile),
                "equity_usd": round(state.equity_usd, 4),
                "open_positions_count": len(state.positions),
            }
            append_jsonl(ledger_path, receipt)
            return receipt

        verified_acct_id: Optional[str] = None
        if mode == ExecutionMode.LIVE_SMALL:
            broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
            live_broker = broker
            # Allow NAV above cap until we read real live account equity (avoids default --nav-usd false reject)
            verified_acct_id = broker.verify_account_identity(
                eval_now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True
            )
            _sync_live_account_and_positions(
                state, broker, params, eval_now_ms, reject_unmanaged=True
            )
            guard.validate_activation(
                eval_now, state.equity_usd, authenticated_account_id=verified_acct_id
            )
        else:
            ShadowBroker().mark_to_market(state, snap.live_bbo)

        _check_portfolio_halts(state, guard)

        pending_exits = [s for s, p in state.positions.items() if p.pending_exit_reason is not None]
        if pending_exits:
            raise RiskRejectionError(
                f"pending exit(s) {sorted(pending_exits)} must finish via monitor before opening new entries"
            )

        # Compute tradability at target bounded slot notional BEFORE signal filtering
        _, _, max_order_usd, max_slip_bps = guard.effective_order_limits(state.equity_usd)
        slip_guard = 1.0 + max_slip_bps / 1e4
        eff_slot_usd = min(state.equity_usd * params.slot_weight, max_order_usd)
        tradable: set[str] = set()
        for sym in snap.alt_series_by_symbol:
            inst = snap.instruments.get(sym)
            bbo = snap.live_bbo.get(sym)
            if inst is None or inst.status != "Trading" or bbo is None:
                continue
            bid, ask = bbo
            if not (math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid):
                continue
            cap_px = ask * slip_guard
            q_down = round_qty_down(eff_slot_usd / cap_px, inst.qty_step)
            if q_down >= inst.min_order_qty and (q_down * ask) >= inst.min_notional_usd:
                tradable.add(sym)

        active_cooldowns = {
            s for s, until_ms in state.symbol_cooldown_until_ms.items() if until_ms > eval_now_ms
        }
        try:
            scan_eval = evaluate_4h_breakout_scan(
                btc_series=snap.btc_series,
                alt_series_by_symbol=snap.alt_series_by_symbol,
                profile=profile,
                expected_bar_ts_ms=snap.last_closed_4h_bar_ms,
                held_symbols=state.positions.keys(),
                cooldown_symbols=active_cooldowns,
                tradable_symbols=tradable,
                limits=guard.limits,
            )
        except ValueError as exc:
            raise RiskRejectionError(str(exc)) from exc

        avail_slots = max(0, params.max_slots - len(state.positions))
        entry_intents: List[EntryOrderIntent] = []
        skipped_due_to_halt = state.day_new_entry_halted or state.paused

        if (not skipped_due_to_halt) and avail_slots > 0 and scan_eval.candidates:
            for cand in scan_eval.candidates:
                if len(entry_intents) >= avail_slots:
                    break
                inst = snap.instruments.get(cand.symbol)
                bbo = snap.live_bbo.get(cand.symbol)
                if inst is None or bbo is None:
                    continue
                bid, ask = bbo
                mid = 0.5 * (bid + ask)
                spread_bps = (ask - bid) / mid * 1e4
                if spread_bps > max_slip_bps:
                    continue
                cap_px = ask * slip_guard
                qty = round_qty_down(eff_slot_usd / cap_px, inst.qty_step)
                notional = qty * ask
                if qty < inst.min_order_qty or notional < inst.min_notional_usd:
                    continue
                entry_intents.append(
                    EntryOrderIntent(
                        symbol=cand.symbol,
                        bybit_symbol=inst.bybit_symbol,
                        qty=qty,
                        notional_usd=notional,
                        bid_price=bid,
                        ask_price=ask,
                        ref_price=mid,
                        sl_price=ask * (1.0 - params.hard_sl_pct),
                        oi_chg_7d_coin=cand.oi_chg_7d_coin,
                        prem_24h_bps=cand.prem_24h_bps,
                    )
                )

        check_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
        data_age_sec = (check_now - snap.fetched_at_utc).total_seconds()
        submitted_orders: List[TradeReceipt] = []
        if entry_intents:
            guard.validate_entry_orders(
                state=state,
                entries=entry_intents,
                data_age_sec=data_age_sec,
                now_utc=check_now,
                authenticated_account_id=verified_acct_id,
            )
            if mode == ExecutionMode.LIVE_SMALL:
                assert live_broker is not None
                check_now_ms = int(check_now.timestamp() * 1000)
                next_full_hour_ms = ((check_now_ms // ONE_H_MS) + 1) * ONE_H_MS
                for ent in entry_intents:
                    rec = live_broker.submit_ioc_long_entry(
                        ent, snap.instruments[ent.symbol], check_now, state.equity_usd
                    )
                    submitted_orders.append(rec)
                # Reconcile actual exchange-filled positions after IOC entry submissions
                live_eq_post, live_pos_post = live_broker.fetch_equity_and_positions()
                state.equity_usd = live_eq_post
                ent_by_sym = {e.symbol: e for e in entry_intents}
                for sym_p, (sq, avg_px, mark_px) in live_pos_post.items():
                    if sq <= 0.0:
                        continue
                    if sym_p in state.positions:
                        state.positions[sym_p].qty = sq
                        state.positions[sym_p].last_mark_price = mark_px
                    elif sym_p in ent_by_sym:
                        e_meta = ent_by_sym[sym_p]
                        state.positions[sym_p] = OpenPosition(
                            symbol=sym_p,
                            bybit_symbol=sym_p,
                            qty=sq,
                            entry_price=avg_px,
                            peak_price=max(avg_px, mark_px),
                            sl_price=avg_px * (1.0 - params.hard_sl_pct),
                            last_mark_price=mark_px,
                            opened_at_ms=check_now_ms,
                            deadline_ms=check_now_ms + params.max_hold_hours * ONE_H_MS,
                            last_peak_check_ms=next_full_hour_ms,
                            last_funding_settled_ms=check_now_ms,
                            entry_oi_chg_7d=e_meta.oi_chg_7d_coin,
                            entry_prem_24h_bps=e_meta.prem_24h_bps,
                        )
            else:
                sb = ShadowBroker()
                for idx, ent in enumerate(entry_intents):
                    submitted_orders.append(sb.open_long(state, ent, check_now, params, seq_idx=idx))

        confirmed_fills = [f for f in submitted_orders if f.qty > 0.0]
        state.last_scan_bar_ms = snap.last_closed_4h_bar_ms
        atomic_write_json(state_path, state.to_dict())

        receipt = {
            "event": "scan_completed",
            "timestamp_utc": check_now.isoformat(),
            "mode": mode.value,
            "profile": profile.value,
            "spec_version": SPEC_VERSION,
            "spec_sha256": spec_sha256(profile),
            "bar_ts_ms": scan_eval.bar_ts_ms,
            "bar_close_utc": scan_eval.bar_close_utc,
            "btc_close": round(scan_eval.btc_close, 2),
            "btc_ema20d": round(scan_eval.btc_ema20d, 2),
            "btc_regime_ok": scan_eval.btc_regime_ok,
            "eligible_symbol_count": scan_eval.eligible_symbol_count,
            "candidates_count": len(scan_eval.candidates),
            "top_candidates": [
                {
                    "symbol": c.symbol,
                    "oi_chg_7d_pct": round(c.oi_chg_7d_coin * 100.0, 2),
                    "prem_24h_bps": round(c.prem_24h_bps, 2),
                    "breakout_bps": round(c.breakout_bps, 2),
                    "turn_24h_m": round(c.turn_24h_usd / 1e6, 2),
                    "oi_usd_m": round(c.oi_usd / 1e6, 2),
                }
                for c in scan_eval.candidates[:8]
            ],
            "orders_submitted": len(submitted_orders),
            "entries_opened": len(confirmed_fills),
            "open_positions_count": len(state.positions),
            "open_symbols": sorted(state.positions.keys()),
            "equity_usd": round(state.equity_usd, 4),
            "day_new_entry_halted": state.day_new_entry_halted,
            "paused": state.paused,
            "submitted_orders": [asdict(f) for f in submitted_orders],
            "fills": [asdict(f) for f in confirmed_fills],
        }
        append_jsonl(ledger_path, receipt)
        return receipt


def run_monitor_cycle(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    live_bbo: Optional[Mapping[str, Tuple[float, float]]] = None,
    instruments: Optional[Mapping[str, InstrumentMeta]] = None,
    high_low_by_symbol: Optional[Mapping[str, Tuple[float, float]]] = None,
    bars_1h_by_symbol: Optional[Mapping[str, list[Tuple[int, float, float]]]] = None,
    funding_by_symbol: Optional[Mapping[str, float]] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    now_utc: Optional[datetime.datetime] = None,
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
) -> dict:
    """Monitor open Engine 3A positions: settle funding, track peaks chronologically, enforce exits."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    now_ms = int(now.timestamp() * 1000)
    state_path, ledger_path = _state_paths(state_dir)
    params = params_for_profile(profile)
    guard = RiskGuard(
        mode=mode,
        profile=profile,
        limits=risk_limits_for_profile(profile),
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )

    with _state_dir_lock(state_dir):
        if not os.path.exists(state_path):
            raise RiskRejectionError(f"no state file found at {state_path}; run scan first")
        with open(state_path, "r", encoding="utf-8") as f:
            state = RuntimeState.from_dict(json.load(f))
        if state.mode != mode.value or state.profile != profile.value:
            raise RiskRejectionError("state mode/profile mismatch")
        _roll_utc_day_if_needed(state, now)
        _prune_expired_cooldowns(state, now_ms)

        if mode == ExecutionMode.LIVE_SMALL:
            broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
            live_broker = broker
            broker.verify_account_identity(now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True)
            _sync_live_account_and_positions(
                state, broker, params, now_ms, reject_unmanaged=False
            )

        held_syms = sorted(state.positions.keys())
        online_mode = live_bbo is None
        if live_bbo is not None and instruments is not None:
            fetched_insts, fetched_bbo = dict(instruments), dict(live_bbo)
        elif live_bbo is not None:
            fetched_insts, fetched_bbo = {}, dict(live_bbo)
        else:
            fetched_insts, fetched_bbo = fetch_instruments_and_bbo(held_syms)

        eff_funding: Dict[str, float] = {}
        eff_bars: Dict[str, list[Tuple[int, float, float]]] = {}
        if funding_by_symbol is not None:
            eff_funding = {k: float(v) for k, v in funding_by_symbol.items()}
        elif online_mode and mode == ExecutionMode.SHADOW:
            for sym in held_syms:
                pos = state.positions[sym]
                fr = fetch_funding_between(pos.bybit_symbol, pos.last_funding_settled_ms, now_ms)
                if fr is None:
                    raise RiskRejectionError(f"failed to fetch funding for open position {sym}")
                eff_funding[sym] = fr

        if bars_1h_by_symbol is not None:
            eff_bars = {k: list(v) for k, v in bars_1h_by_symbol.items()}
        elif high_low_by_symbol is not None:
            eff_bars = {
                k: [(now_ms - ONE_H_MS, float(v[0]), float(v[1]))]
                for k, v in high_low_by_symbol.items()
            }
        elif online_mode:
            for sym in held_syms:
                pos = state.positions[sym]
                bars = fetch_closed_1h_bars_since(pos.bybit_symbol, pos.last_peak_check_ms, now_ms)
                if bars:
                    eff_bars[sym] = bars

        if mode == ExecutionMode.SHADOW:
            ShadowBroker().mark_to_market(
                state,
                fetched_bbo,
                funding_by_symbol=eff_funding if eff_funding else None,
                now_ms=now_ms,
            )

        emergency_flatten = _check_portfolio_halts(state, guard)

        exits_to_execute: List[Tuple[str, float, float, float, str]] = []
        latched_dirty = False
        for sym in list(state.positions.keys()):
            pos = state.positions[sym]
            bbo = fetched_bbo.get(sym)
            if bbo is None or bbo[0] <= 0.0 or bbo[1] <= bbo[0]:
                if emergency_flatten or state.paused:
                    pos.pending_exit_reason = pos.pending_exit_reason or "emergency_dd_pause"
                    latched_dirty = True
                continue
            bid, ask = bbo
            mid = 0.5 * (bid + ask)
            if emergency_flatten or state.paused:
                reason = pos.pending_exit_reason or "emergency_dd_pause"
                if pos.pending_exit_reason != reason:
                    pos.pending_exit_reason = reason
                    latched_dirty = True
                exits_to_execute.append((sym, bid, ask, bid, reason))
                continue
            sym_bars = eff_bars.get(sym, [])
            new_peak, trig = evaluate_position_exit(pos, sym_bars, mid, now_ms, params)
            pos.peak_price = new_peak
            if sym_bars:
                pos.last_peak_check_ms = max(ts for ts, _, _ in sym_bars) + ONE_H_MS
            if trig is not None:
                if pos.pending_exit_reason != trig.reason:
                    pos.pending_exit_reason = trig.reason
                    latched_dirty = True
                exits_to_execute.append((sym, bid, ask, trig.trigger_price, trig.reason))

        # Atomically persist latched pending_exit_reason BEFORE submitting any exit order!
        if latched_dirty:
            atomic_write_json(state_path, state.to_dict())

        submitted_exits: List[TradeReceipt] = []
        if exits_to_execute:
            if mode == ExecutionMode.LIVE_SMALL:
                assert live_broker is not None
                for sym, bid, ask, _trig_px, reason in exits_to_execute:
                    pos = state.positions[sym]
                    inst = fetched_insts.get(sym)
                    if inst is None:
                        continue
                    submitted_exits.extend(
                        live_broker.submit_reduce_only_exit(
                            sym, pos.qty, bid, ask, inst, reason, now, state.equity_usd
                        )
                    )
                # Reconcile actual live positions before clearing tracked positions
                live_eq_post, live_pos_post = live_broker.fetch_equity_and_positions()
                state.equity_usd = live_eq_post
                for sym, _bid, _ask, _trig_px, _reason in exits_to_execute:
                    if sym in live_pos_post and live_pos_post[sym][0] > 0.0:
                        state.positions[sym].qty = live_pos_post[sym][0]
                        state.positions[sym].last_mark_price = live_pos_post[sym][2]
                    else:
                        state.positions.pop(sym, None)
                        state.symbol_cooldown_until_ms[sym] = (
                            now_ms + params.symbol_cooldown_hours * ONE_H_MS
                        )
            else:
                sb = ShadowBroker()
                for idx, (sym, bid, _ask, trig_px, reason) in enumerate(exits_to_execute):
                    submitted_exits.append(
                        sb.close_long(state, sym, bid, trig_px, reason, now, params, seq_idx=idx)
                    )

        confirmed_exits = [e for e in submitted_exits if e.qty > 0.0]
        atomic_write_json(state_path, state.to_dict())

        peak = max(state.peak_equity_usd, state.equity_usd, 1e-9)
        dd_pct = max(0.0, 1.0 - state.equity_usd / peak)
        receipt = {
            "event": "monitor_completed",
            "timestamp_utc": now.isoformat(),
            "mode": mode.value,
            "profile": profile.value,
            "equity_usd": round(state.equity_usd, 4),
            "peak_equity_usd": round(state.peak_equity_usd, 4),
            "dd_pct": round(dd_pct * 100.0, 4),
            "open_positions_count": len(state.positions),
            "open_symbols": sorted(state.positions.keys()),
            "pending_exit_symbols": sorted(
                s for s, p in state.positions.items() if p.pending_exit_reason is not None
            ),
            "exit_orders_submitted": len(submitted_exits),
            "exits_count": len(confirmed_exits),
            "submitted_exits": [asdict(f) for f in submitted_exits],
            "exits": [asdict(f) for f in confirmed_exits],
            "paused": state.paused,
            "pause_reason": state.pause_reason,
            "day_new_entry_halted": state.day_new_entry_halted,
        }
        append_jsonl(ledger_path, receipt)
        return receipt


def _build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Monday Engine 3A demon_oi_breakout Shadow / LiveSmall runner")
    p.add_argument("command", choices=["verify-spec", "scan", "monitor", "status"])
    p.add_argument(
        "--mode",
        choices=[m.value for m in ExecutionMode],
        default=ExecutionMode.SHADOW.value,
    )
    p.add_argument(
        "--profile",
        choices=[pr.value for pr in StrategyProfile],
        default=StrategyProfile.DEMON_OI_BREAKOUT_V1.value,
    )
    p.add_argument("--state-dir", default="/tmp/monday_demon_oi_breakout_shadow")
    p.add_argument("--nav-usd", type=float, default=5000.0)
    p.add_argument("--envelope", default=None)
    p.add_argument("--confirm-live-small", action="store_true")
    p.add_argument("--force-same-bar", action="store_true")
    return p


def main(argv: Optional[list[str]] = None) -> int:
    args = _build_parser().parse_args(argv)
    mode = ExecutionMode(args.mode)
    profile = StrategyProfile(args.profile)

    if args.command == "verify-spec":
        print(
            json.dumps(
                {
                    "spec_version": SPEC_VERSION,
                    "profile": profile.value,
                    "spec_sha256": spec_sha256(profile),
                    "spec": build_frozen_spec(profile),
                },
                indent=2,
                sort_keys=True,
            )
        )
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
        summary = {
            "mode": st.get("mode"),
            "profile": st.get("profile"),
            "equity_usd": round(float(st.get("equity_usd", 0.0)), 4),
            "peak_equity_usd": round(float(st.get("peak_equity_usd", 0.0)), 4),
            "paused": st.get("paused"),
            "pause_reason": st.get("pause_reason"),
            "day_new_entry_halted": st.get("day_new_entry_halted"),
            "last_scan_bar_ms": st.get("last_scan_bar_ms"),
            "open_positions_count": len(st.get("positions", {})),
            "open_symbols": sorted((st.get("positions") or {}).keys()),
            "total_trades": st.get("total_trades"),
            "win_trades": st.get("win_trades"),
            "sl_hits": st.get("sl_hits"),
            "trail_hits": st.get("trail_hits"),
            "ttl_hits": st.get("ttl_hits"),
            "cumulative_realized_pnl_usd": round(float(st.get("cumulative_realized_pnl_usd", 0.0)), 4),
            "cumulative_funding_usd": round(float(st.get("cumulative_funding_usd", 0.0)), 4),
            "cumulative_fees_usd": round(float(st.get("cumulative_fees_usd", 0.0)), 4),
            "last_ledger_event": last_rec,
        }
        print(json.dumps(summary, indent=2, sort_keys=True))
        return 0

    env_obj = LiveSmallEnvelope.from_file(args.envelope) if args.envelope else None
    try:
        if args.command == "scan":
            res = run_scan_cycle(
                state_dir=args.state_dir,
                mode=mode,
                profile=profile,
                initial_nav_usd=args.nav_usd,
                envelope=env_obj,
                confirm_live_small=args.confirm_live_small,
                force_same_bar=args.force_same_bar,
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
