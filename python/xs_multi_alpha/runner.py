"""CLI entrypoint for standalone xs_multi_alpha Shadow / gated LiveSmall runtime.

Usage examples:
  python3 -m python.xs_multi_alpha.runner verify-spec --profile main_b_allweather_4f
  python3 -m python.xs_multi_alpha.runner rebalance --state-dir /tmp/xs_shadow --nav-usd 5000
  python3 -m python.xs_multi_alpha.runner monitor   --state-dir /tmp/xs_shadow
  python3 -m python.xs_multi_alpha.runner status    --state-dir /tmp/xs_shadow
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
from typing import Callable, Dict, Iterator, Mapping, Optional, Sequence, Tuple

from .bybit_exec import (
    BybitV5LiveSmallBroker,
    PostOnlyChasePolicy,
    ShadowBroker,
    append_jsonl,
    atomic_write_json,
    build_rebalance_intents,
    compute_post_rebalance_weights,
    min_tradable_weight_for_instrument,
    round_qty_down,
    split_intents_to_max_order_usd,
)
from .market_data import (
    Breakout4hOverlaySnapshot,
    DAY_MS,
    ONE_H_MS,
    InstrumentMeta,
    LiveMarketSnapshot,
    compute_last_closed_4h_bar_open_ms,
    compute_last_closed_utc_day_ms,
    fetch_4h_breakout_overlay_snapshot,
    fetch_bybit_funding_by_day_between,
    fetch_bybit_instruments_and_bbo,
    fetch_closed_1h_bars_since,
    fetch_full_market_bybit_snapshot,
    fetch_live_market_snapshot,
)
from .risk import (
    BreakoutPositionState,
    ExecutionMode,
    IntradayRiskDecision,
    LiveSmallEnvelope,
    OrderIntent,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from .signals import compute_target_weights, evaluate_4h_breakout_overlay
from .spec import (
    BYBIT_SYMBOL_MAP,
    CANON_40_SYMBOLS,
    MICRO_10C_TOP_K,
    SPEC_VERSION,
    StrategyProfile,
    build_frozen_spec,
    dual_sleeve_breakout_params,
    full_market_oi_mom_params,
    is_dual_sleeve_breakout_profile,
    is_full_market_oi_mom_profile,
    is_micro_10c_profile,
    micro_10c_target_gross,
    risk_limits_for_profile,
    spec_sha256,
)


def _build_symbol_maps(
    profile: StrategyProfile,
    state: RuntimeState,
    extra_syms: Sequence[str] = (),
) -> Tuple[Dict[str, str], Dict[str, str]]:
    """Build (canonical->bybit, bybit->canonical) symbol maps for Canon-40 or dynamic full-market profiles."""
    if is_full_market_oi_mom_profile(profile):
        bybit_map: Dict[str, str] = {s: s for s in extra_syms}
        for s, p in state.positions.items():
            bybit_map[s] = p.bybit_symbol
        canon_by_bb = {v: k for k, v in bybit_map.items()}
        return bybit_map, canon_by_bb
    bybit_map = {**{s: p.bybit_symbol for s, p in state.positions.items()}, **BYBIT_SYMBOL_MAP}
    canon_by_bb = {v: k for k, v in bybit_map.items()}
    return bybit_map, canon_by_bb


def _settle_shadow_funding_and_mtm(
    state: RuntimeState,
    snap: LiveMarketSnapshot,
    eval_now: datetime.datetime,
    online_mode: bool,
) -> None:
    """Settle Shadow funding accrued on held positions (online or offline snapshot) and mark to market."""
    shadow_broker = ShadowBroker()
    snap_end_ms = snap.last_closed_day_ms + DAY_MS
    eval_now_ms = int(eval_now.timestamp() * 1000)
    held_syms = [s for s, p in state.positions.items() if abs(p.qty) > 1e-12]
    if online_mode and held_syms and state.last_funding_settled_ms is not None and eval_now_ms > state.last_funding_settled_ms:
        online_funding_pnl = 0.0
        for sym in held_syms:
            pos = state.positions[sym]
            bp_f = state.breakout_positions.get(sym) or state.pending_breakout_entries.get(sym)
            pos_opened_ms = bp_f.opened_at_ms if bp_f is not None else 0
            sym_since_ms = max(state.last_funding_settled_ms, pos_opened_ms)
            if eval_now_ms <= sym_since_ms:
                continue
            by_day = fetch_bybit_funding_by_day_between(
                pos.bybit_symbol, sym_since_ms, eval_now_ms
            )
            if by_day is None:
                raise RiskRejectionError(
                    f"failed to fetch live Bybit funding settlements for held Shadow position {sym}"
                )
            ds = snap.series_by_symbol.get(sym)
            close_by_day = (
                {ts: c for ts, c in zip(ds.day_ts_ms, ds.close) if math.isfinite(c) and c > 0.0}
                if ds is not None
                else {}
            )
            for td, rate in by_day.items():
                if not math.isfinite(rate):
                    raise RiskRejectionError(f"non-finite Bybit funding rate for {sym} on day_ts={td}")
                bbo = snap.live_bbo.get(sym)
                live_mid = (
                    0.5 * (bbo[0] + bbo[1])
                    if (bbo is not None and bbo[0] > 0.0 and bbo[1] > bbo[0])
                    else pos.last_mark_price
                )
                px_day = close_by_day.get(td, live_mid)
                online_funding_pnl += -(pos.qty * px_day) * rate
        state.equity_usd += online_funding_pnl
        state.cumulative_funding_usd += online_funding_pnl
        state.funding_epoch_start_ms = eval_now_ms
        state.last_funding_settled_ms = eval_now_ms
        state.intraday_funding_settled_rates = {}
        state.funding_settled_by_day = {}
    else:
        epoch_start_ms = (
            state.funding_epoch_start_ms
            if state.funding_epoch_start_ms is not None
            else state.last_funding_settled_ms
        )
        if held_syms and epoch_start_ms is not None and snap_end_ms > epoch_start_ms:
            multi_day_funding_pnl = 0.0
            unsettled_after_snap_syms: set[str] = set()
            for sym in held_syms:
                pos = state.positions[sym]
                bp_f = state.breakout_positions.get(sym) or state.pending_breakout_entries.get(sym)
                pos_opened_ms = bp_f.opened_at_ms if bp_f is not None else 0
                sym_epoch_start_ms = max(epoch_start_ms, pos_opened_ms)
                if sym_epoch_start_ms >= snap_end_ms:
                    unsettled_after_snap_syms.add(sym)
                    continue
                ds = snap.series_by_symbol.get(sym)
                if ds is None:
                    raise RiskRejectionError(f"missing daily series to settle funding for held Shadow position {sym}")
                epoch_indices = [
                    i
                    for i, ts in enumerate(ds.day_ts_ms)
                    if (ts + DAY_MS) > sym_epoch_start_ms and ts < snap_end_ms
                ]
                if not epoch_indices:
                    raise RiskRejectionError(
                        f"missing unsettled funding days for held Shadow position {sym}"
                    )
                for idx in epoch_indices:
                    fr_day = ds.fr_bybit_daily[idx]
                    if not math.isfinite(fr_day):
                        raise RiskRejectionError(
                            f"missing or non-finite funding rate for held Shadow position {sym} on day_ts={ds.day_ts_ms[idx]}"
                        )
                eff_day_rates: list[tuple[int, float]] = []
                for idx in epoch_indices:
                    ts = ds.day_ts_ms[idx]
                    day_rate = ds.fr_bybit_daily[idx]
                    if ts < sym_epoch_start_ms < (ts + DAY_MS):
                        held_frac = ((ts + DAY_MS) - sym_epoch_start_ms) / float(DAY_MS)
                        day_rate = day_rate * max(0.0, min(1.0, held_frac))
                    eff_day_rates.append((idx, day_rate))
                scalar_already = state.intraday_funding_settled_rates.get(sym, 0.0)
                if state.funding_settled_by_day and scalar_already == 0.0:
                    for idx, day_rate in eff_day_rates:
                        day_key = str(ds.day_ts_ms[idx])
                        settled_that_day = state.funding_settled_by_day.get(day_key, {}).get(sym, 0.0)
                        rem_rate = day_rate - settled_that_day
                        px_day = ds.close[idx] if (math.isfinite(ds.close[idx]) and ds.close[idx] > 0.0) else pos.last_mark_price
                        multi_day_funding_pnl += -(pos.qty * px_day) * rem_rate
                elif scalar_already != 0.0:
                    total_epoch_rate = sum(r for _, r in eff_day_rates)
                    rem_rate = total_epoch_rate - scalar_already
                    last_px = ds.close[epoch_indices[-1]]
                    px_ref = last_px if (math.isfinite(last_px) and last_px > 0.0) else pos.last_mark_price
                    multi_day_funding_pnl += -(pos.qty * px_ref) * rem_rate
                else:
                    for idx, day_rate in eff_day_rates:
                        px_day = ds.close[idx] if (math.isfinite(ds.close[idx]) and ds.close[idx] > 0.0) else pos.last_mark_price
                        multi_day_funding_pnl += -(pos.qty * px_day) * day_rate
            state.equity_usd += multi_day_funding_pnl
            state.cumulative_funding_usd += multi_day_funding_pnl
            state.funding_epoch_start_ms = snap_end_ms
            state.last_funding_settled_ms = max(state.last_funding_settled_ms or 0, snap_end_ms)
            state.intraday_funding_settled_rates = {
                k: v for k, v in state.intraday_funding_settled_rates.items() if k in unsettled_after_snap_syms
            }
            state.funding_settled_by_day = {
                dk: dv for dk, dv in state.funding_settled_by_day.items() if int(dk) >= snap_end_ms
            }
        elif not held_syms:
            state.intraday_funding_settled_rates = {}
            state.funding_settled_by_day = {}
        elif state.funding_epoch_start_ms is None or snap_end_ms > state.funding_epoch_start_ms:
            state.funding_epoch_start_ms = snap_end_ms
            state.last_funding_settled_ms = max(state.last_funding_settled_ms or 0, snap_end_ms)
            state.intraday_funding_settled_rates = {}
            state.funding_settled_by_day = {
                dk: dv for dk, dv in state.funding_settled_by_day.items() if int(dk) >= snap_end_ms
            }
    shadow_broker.mark_to_market(state, snap.live_bbo, funding_rates_since_last=None)


def _advance_daily_risk_anchors_for_new_day(
    state: RuntimeState,
    snap_day_utc: str,
    live_bbo: Mapping[str, Tuple[float, float]],
) -> None:
    """Roll daily risk anchors on a new UTC day while preserving uncompleted stops/halves."""
    if state.daily_refs_day_utc == snap_day_utc:
        return
    state.day_peak_equity_usd = state.equity_usd
    state.daily_refs_day_utc = snap_day_utc
    state.stopped_symbols_today = []
    if not state.halve_target_abs_qty:
        state.halved_today = False
    state.daily_ref_prices = {
        sym: 0.5 * (bbo[0] + bbo[1])
        for sym, bbo in live_bbo.items()
        if bbo[0] > 0.0 and bbo[1] > bbo[0]
    }
    for pos in state.positions.values():
        if pos.symbol in state.daily_ref_prices:
            pos.last_mark_price = state.daily_ref_prices[pos.symbol]
        pos.day_ref_price = pos.last_mark_price
        pos.stopped_today = False


def _state_paths(state_dir: str) -> tuple[str, str]:
    return os.path.join(state_dir, "state.json"), os.path.join(state_dir, "ledger.jsonl")


@contextlib.contextmanager
def _state_dir_lock(state_dir: str) -> Iterator[None]:
    """Serialize rebalance and monitor mutations on the same state_dir across processes."""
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


def _reconcile_breakout_positions_with_holdings(
    state: RuntimeState,
    now_ms: int,
    cooldown_hours: int,
    hard_sl_pct: float = 0.10,
    min_qty_by_sym: Optional[Mapping[str, float]] = None,
    clear_unfilled_pending: bool = False,
) -> bool:
    """Sync tracked/pending Sleeve B breakout slots with state.positions without advancing peak_price prematurely."""
    mutated = False
    before_cd_len = len(state.breakout_cooldown_until_ms)
    state.breakout_cooldown_until_ms = {
        s: ts for s, ts in state.breakout_cooldown_until_ms.items() if ts > now_ms
    }
    if len(state.breakout_cooldown_until_ms) != before_cd_len:
        mutated = True

    for sym in list(state.pending_breakout_entries.keys()):
        pend = state.pending_breakout_entries[sym]
        pos = state.positions.get(sym)
        min_q = (
            float(min_qty_by_sym[sym])
            if (min_qty_by_sym is not None and sym in min_qty_by_sym)
            else 1e-9
        )
        if pos is not None and pos.qty >= max(min_q * 0.5, 1e-12):
            ep = (
                pos.entry_price
                if pos.entry_price > 0.0
                else (pend.entry_price if pend.entry_price > 0.0 else pos.last_mark_price)
            )
            if sym not in state.breakout_positions:
                state.breakout_positions[sym] = BreakoutPositionState(
                    symbol=sym,
                    bybit_symbol=pos.bybit_symbol,
                    qty=pos.qty,
                    entry_price=ep,
                    peak_price=ep,
                    bar_peak_price=ep,
                    sl_price=ep * (1.0 - hard_sl_pct),
                    opened_at_ms=pend.opened_at_ms,
                    deadline_ms=pend.deadline_ms,
                    last_peak_check_ms=pend.last_peak_check_ms,
                    last_evaluated_1h_bar_ms=pend.last_evaluated_1h_bar_ms,
                    entry_oi_chg_7d=pend.entry_oi_chg_7d,
                    entry_prem_24h_bps=pend.entry_prem_24h_bps,
                )
            state.pending_breakout_entries.pop(sym, None)
            mutated = True
        elif clear_unfilled_pending:
            state.pending_breakout_entries.pop(sym, None)
            mutated = True

    cooldown_ms = int(cooldown_hours) * ONE_H_MS
    for sym in list(state.breakout_positions.keys()):
        bp = state.breakout_positions[sym]
        pos = state.positions.get(sym)
        min_q = (
            float(min_qty_by_sym[sym])
            if (min_qty_by_sym is not None and sym in min_qty_by_sym)
            else 1e-9
        )
        if pos is None or pos.qty < max(min_q * 0.5, 1e-12):
            state.breakout_positions.pop(sym, None)
            state.breakout_cooldown_until_ms[sym] = max(
                state.breakout_cooldown_until_ms.get(sym, 0),
                now_ms + cooldown_ms,
            )
            mutated = True
        else:
            if abs(bp.qty - pos.qty) > 1e-12:
                bp.qty = pos.qty
                mutated = True
    return mutated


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
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
    chase_policy: Optional[PostOnlyChasePolicy] = None,
    bbo_fetcher: Optional[Callable[[Sequence[str]], Mapping[str, Tuple[float, float]]]] = None,
    sleep_fn: Optional[Callable[[float], None]] = None,
    breakout_snapshot: Optional[Breakout4hOverlaySnapshot] = None,
) -> dict:
    """Execute one fail-closed daily rebalance cycle and emit durable audit receipt."""
    start_now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    state_path, ledger_path = _state_paths(state_dir)

    guard = RiskGuard(
        mode=mode,
        profile=profile,
        limits=risk_limits_for_profile(profile),
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )
    # Fail fast before expensive market-data fan-out if state is already paused or envelope invalid.
    with _state_dir_lock(state_dir):
        pre_state = load_or_init_state(state_dir, mode, profile, initial_nav_usd)
        guard.validate_activation(
            start_now,
            pre_state.equity_usd,
            allow_nav_above_cap_for_reduce_only=(mode == ExecutionMode.LIVE_SMALL),
        )
        if pre_state.paused:
            raise RiskRejectionError(
                f"runtime paused ({pre_state.pause_reason}); manual review and reset required"
            )
        if mode == ExecutionMode.SHADOW:
            active_stops = [
                s
                for s in pre_state.pending_coin_stops
                if s in pre_state.positions and abs(pre_state.positions[s].qty) > 1e-12
            ]
            if active_stops:
                raise RiskRejectionError(
                    f"pending single-coin stops {active_stops} must finish via monitor before rebalancing"
                )
            if pre_state.halve_target_abs_qty:
                raise RiskRejectionError(
                    f"pending emergency halve {sorted(pre_state.halve_target_abs_qty.keys())} must finish via monitor before rebalancing"
                )

    # Fetch market data outside lock so intraday monitor is never blocked during history fan-out.
    if snapshot is not None:
        snap = snapshot
    elif is_full_market_oi_mom_profile(profile):
        fm = full_market_oi_mom_params(profile)
        last_closed_ms = compute_last_closed_utc_day_ms(start_now)
        snap_day_pre = datetime.datetime.fromtimestamp(
            last_closed_ms / 1000.0, tz=datetime.timezone.utc
        ).strftime("%Y-%m-%d")
        skip_heavy_fetch = False
        if pre_state.last_rebalance_day_utc is not None and not force_same_day:
            days_since_pre = (
                datetime.date.fromisoformat(snap_day_pre)
                - datetime.date.fromisoformat(pre_state.last_rebalance_day_utc)
            ).days
            if 0 <= days_since_pre < fm.rebalance_cadence_days:
                skip_heavy_fetch = True
        if skip_heavy_fetch:
            held_syms = tuple(pre_state.positions.keys())
            held_map = {s: p.bybit_symbol for s, p in pre_state.positions.items()}
            insts_light, bbo_light = fetch_bybit_instruments_and_bbo(held_syms, held_map)
            snap = LiveMarketSnapshot(
                fetched_at_utc=datetime.datetime.now(tz=datetime.timezone.utc),
                last_closed_day_ms=last_closed_ms,
                series_by_symbol={},
                live_bbo=bbo_light,
                instruments=insts_light,
                recent_funding_24h={},
            )
        else:
            snap = fetch_full_market_bybit_snapshot(
                now_utc=start_now,
                lookback_days=fm.lookback_days,
                extra_symbols=tuple(
                    dict.fromkeys(
                        (
                            *pre_state.positions.keys(),
                            *pre_state.breakout_positions.keys(),
                            *pre_state.pending_breakout_entries.keys(),
                        )
                    )
                ),
            )
    else:
        snap = fetch_live_market_snapshot(now_utc=start_now)

    bo_snap: Optional[Breakout4hOverlaySnapshot] = breakout_snapshot
    if bo_snap is None and snapshot is None and is_dual_sleeve_breakout_profile(profile):
        expected_4h_pre = compute_last_closed_4h_bar_open_ms(start_now)
        if pre_state.last_breakout_scan_4h_ms != expected_4h_pre or force_same_day:
            bo_snap = fetch_4h_breakout_overlay_snapshot(
                now_utc=start_now,
                extra_symbols=tuple(
                    dict.fromkeys(
                        (
                            *pre_state.positions.keys(),
                            *pre_state.breakout_positions.keys(),
                            *pre_state.pending_breakout_entries.keys(),
                        )
                    )
                ),
            )

    # Acquire exclusive state_dir lock and RE-LOAD state from disk so a concurrent monitor kill-switch
    # cannot be overwritten or bypassed by stale pre-fetch state!
    with _state_dir_lock(state_dir):
        return _execute_rebalance_under_lock(
            state_dir=state_dir,
            state_path=state_path,
            ledger_path=ledger_path,
            mode=mode,
            profile=profile,
            initial_nav_usd=initial_nav_usd,
            guard=guard,
            snap=snap,
            force_same_day=force_same_day,
            now_utc=now_utc,
            live_broker=live_broker,
            online_mode=(snapshot is None),
            chase_policy=chase_policy,
            bbo_fetcher=bbo_fetcher,
            sleep_fn=sleep_fn,
            bo_snap=bo_snap,
        )


def _execute_breakout_overlay_scan_under_lock(
    *,
    state: RuntimeState,
    state_path: str,
    ledger_path: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    guard: RiskGuard,
    bo_snap: Optional[Breakout4hOverlaySnapshot],
    force_same_bar: bool,
    now_utc: Optional[datetime.datetime],
    live_broker: Optional[BybitV5LiveSmallBroker],
    online_mode: bool,
    chase_policy: Optional[PostOnlyChasePolicy],
    bbo_fetcher: Optional[Callable[[Sequence[str]], Mapping[str, Tuple[float, float]]]],
    sleep_fn: Optional[Callable[[float], None]],
) -> Optional[dict]:
    """Run closed-4h Sleeve B demon-coin OI breakout scan on top of Sleeve A under state_dir lock."""
    if not is_dual_sleeve_breakout_profile(profile) or bo_snap is None:
        return None
    if state.paused or state.halved_today or state.pending_coin_stops or state.halve_target_abs_qty:
        return None

    eval_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
    eval_now_ms = int(eval_now.timestamp() * 1000)
    bo_params = dual_sleeve_breakout_params(profile)
    _reconcile_breakout_positions_with_holdings(
        state, eval_now_ms, bo_params.symbol_cooldown_hours, hard_sl_pct=bo_params.hard_sl_pct
    )

    if state.last_breakout_scan_4h_ms == bo_snap.last_closed_4h_bar_ms and not force_same_bar:
        return None

    bo_all_syms = tuple(
        dict.fromkeys(
            (
                *bo_snap.alt_series_by_symbol.keys(),
                *bo_snap.instruments.keys(),
                *state.positions.keys(),
                *state.pending_breakout_entries.keys(),
            )
        )
    )
    bo_bybit_map, bo_canon_by_bb = _build_symbol_maps(profile, state, bo_all_syms)

    verified_acct_id: Optional[str] = None
    if mode == ExecutionMode.LIVE_SMALL:
        broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
        live_broker = broker
        verified_acct_id = broker.verify_account_identity(
            eval_now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True
        )
        broker.cancel_all_open_orders()
        prev_pos = state.positions
        live_eq, live_pos = broker.fetch_account_equity_and_positions(
            bo_canon_by_bb, reject_unmanaged=False
        )
        for sym, pos in live_pos.items():
            if sym in prev_pos:
                pos.day_ref_price = prev_pos[sym].day_ref_price
                pos.stopped_today = prev_pos[sym].stopped_today
            elif sym in state.daily_ref_prices and state.daily_ref_prices[sym] > 0.0:
                pos.day_ref_price = state.daily_ref_prices[sym]
            elif pos.entry_price > 0.0:
                pos.day_ref_price = pos.entry_price
        state.equity_usd = live_eq
        state.positions = live_pos
        if live_eq > state.peak_equity_usd:
            state.peak_equity_usd = live_eq
        if live_eq > state.day_peak_equity_usd:
            state.day_peak_equity_usd = live_eq
        guard.validate_activation(eval_now, state.equity_usd, authenticated_account_id=verified_acct_id)
    else:
        ShadowBroker().mark_to_market(state, bo_snap.live_bbo, funding_rates_since_last=None)

    bo_min_q = {s: inst.min_order_qty for s, inst in bo_snap.instruments.items()}
    if _reconcile_breakout_positions_with_holdings(
        state,
        eval_now_ms,
        bo_params.symbol_cooldown_hours,
        hard_sl_pct=bo_params.hard_sl_pct,
        min_qty_by_sym=bo_min_q,
        clear_unfilled_pending=True,
    ):
        atomic_write_json(state_path, state.to_dict())

    # Re-evaluate portfolio & single-coin intraday risk gates AFTER refreshing live equity/positions
    # so breakout entries can NEVER open when intraday drawdown has crossed halve/kill-switch gates!
    dec_pre_bo = guard.evaluate_intraday_risk(state, bo_snap.live_bbo, now_ms=eval_now_ms)
    if dec_pre_bo.latch_pause or dec_pre_bo.action != "ok":
        if dec_pre_bo.latch_pause:
            state.paused = True
            state.pause_reason = dec_pre_bo.pause_reason
        for o_pre in dec_pre_bo.reduce_only_intents:
            if o_pre.reason.startswith("single_coin_hard_stop") and o_pre.symbol not in state.pending_coin_stops:
                state.pending_coin_stops.append(o_pre.symbol)
        if dec_pre_bo.action == "emergency_halve" and not state.halved_today and not state.halve_target_abs_qty:
            state.halve_target_abs_qty = {
                s: abs(p.qty) * 0.5 for s, p in state.positions.items() if abs(p.qty) > 1e-12
            }
        atomic_write_json(state_path, state.to_dict())
        return None
    if any(bp.pending_exit_reason is not None for bp in state.breakout_positions.values()):
        return None

    eff_max_gross, eff_max_coin_w, max_order_usd, max_slip_bps = guard.effective_order_limits(state.equity_usd)
    slip_guard = 1.0 + max_slip_bps / 1e4
    slot_w = min(bo_params.slot_weight, eff_max_coin_w * 0.96)
    slot_usd = state.equity_usd * slot_w

    bo_tradable: set[str] = set()
    for sym in bo_snap.alt_series_by_symbol:
        inst = bo_snap.instruments.get(sym)
        bbo = bo_snap.live_bbo.get(sym)
        if inst is None or inst.status != "Trading" or bbo is None:
            continue
        bid, ask = bbo
        if not (math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid):
            continue
        mid = 0.5 * (bid + ask)
        q_down = round_qty_down(slot_usd / (ask * slip_guard), inst.qty_step)
        if q_down >= inst.min_order_qty and (q_down * mid) >= inst.min_notional_usd:
            bo_tradable.add(sym)

    held_all = {s for s, p in state.positions.items() if abs(p.qty) > 1e-12}
    bo_day_utc = datetime.datetime.fromtimestamp(
        compute_last_closed_utc_day_ms(eval_now) / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%d")
    active_day_bo = state.daily_refs_day_utc or state.last_rebalance_day_utc
    is_same_day_bo = active_day_bo is None or active_day_bo == bo_day_utc
    stopped_today_bo: set[str] = set()
    if is_same_day_bo:
        stopped_today_bo = set(state.stopped_symbols_today) | {
            s for s, p in state.positions.items() if p.stopped_today
        }
    active_cd = {s for s, ts in state.breakout_cooldown_until_ms.items() if ts > eval_now_ms}
    try:
        bo_eval = evaluate_4h_breakout_overlay(
            btc_series=bo_snap.btc_series,
            alt_series_by_symbol=bo_snap.alt_series_by_symbol,
            profile=profile,
            expected_bar_ts_ms=bo_snap.last_closed_4h_bar_ms,
            excluded_symbols=held_all | stopped_today_bo,
            cooldown_symbols=active_cd,
            tradable_symbols=bo_tradable,
        )
    except ValueError as exc:
        raise RiskRejectionError(str(exc)) from exc

    cur_gross = 0.0
    for s_cur, p_cur in state.positions.items():
        if abs(p_cur.qty) <= 1e-12:
            continue
        bbo_cur = bo_snap.live_bbo.get(s_cur)
        mk = (
            0.5 * (bbo_cur[0] + bbo_cur[1])
            if (bbo_cur is not None and bbo_cur[0] > 0.0 and bbo_cur[1] > bbo_cur[0])
            else p_cur.last_mark_price
        )
        cur_gross += abs(p_cur.qty * mk) / max(state.equity_usd, 1e-9)

    avail_slots = max(0, bo_params.max_slots - len(state.breakout_positions))
    rem_gross = max(0.0, eff_max_gross - cur_gross - 0.02)

    bo_intents: list[OrderIntent] = []
    cand_by_sym: Dict[str, object] = {}
    for cand in bo_eval.candidates:
        if len(bo_intents) >= avail_slots:
            break
        inst = bo_snap.instruments.get(cand.symbol)
        bbo = bo_snap.live_bbo.get(cand.symbol)
        if inst is None or bbo is None:
            continue
        bid, ask = bbo
        mid = 0.5 * (bid + ask)
        spread_bps = (ask - bid) / mid * 1e4
        if spread_bps > max_slip_bps:
            continue
        eff_w = min(slot_w, rem_gross)
        qty = round_qty_down((state.equity_usd * eff_w) / (ask * slip_guard), inst.qty_step)
        notional = qty * mid
        if qty < inst.min_order_qty or notional < inst.min_notional_usd:
            continue
        w_used = notional / state.equity_usd
        if w_used > rem_gross + 1e-9 or w_used > eff_max_coin_w + 1e-6:
            continue
        bo_intents.append(
            OrderIntent(
                symbol=cand.symbol,
                bybit_symbol=inst.bybit_symbol,
                side="Buy",
                delta_qty=qty,
                notional_usd=notional,
                ref_price=mid,
                bid_price=bid,
                ask_price=ask,
                reduce_only=False,
                reason="breakout_4h_entry",
            )
        )
        cand_by_sym[cand.symbol] = cand
        rem_gross = max(0.0, rem_gross - w_used)

    check_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
    data_age_sec = (check_now - bo_snap.fetched_at_utc).total_seconds()
    if not math.isfinite(data_age_sec) or data_age_sec < -5.0 or data_age_sec > guard.limits.stale_data_max_age_sec:
        raise RiskRejectionError(
            f"stale 4h breakout market data age={data_age_sec:.1f}s (limit={guard.limits.stale_data_max_age_sec}s)"
        )

    bo_fills = []
    if bo_intents:
        sized_bo = (
            split_intents_to_max_order_usd(bo_intents, bo_snap.instruments, max_order_usd, max_slippage_bps=max_slip_bps)
            if mode == ExecutionMode.LIVE_SMALL
            else bo_intents
        )
        post_w = compute_post_rebalance_weights(
            state, sized_bo, bo_snap.live_bbo, worst_case_partial_fill=(mode == ExecutionMode.LIVE_SMALL)
        )
        post_gross = sum(abs(w) for w in post_w.values())
        post_max_coin = max((abs(w) for w in post_w.values()), default=0.0)
        if post_gross > eff_max_gross + 1e-5 or post_max_coin > eff_max_coin_w + 1e-6:
            raise RiskRejectionError(
                f"breakout overlay post-trade breach: gross={post_gross:.4f}/{eff_max_gross:.4f}, coin={post_max_coin:.4f}/{eff_max_coin_w:.4f}"
            )
        reopened_bo = sorted({o.symbol for o in sized_bo if (not o.reduce_only) and o.symbol in stopped_today_bo})
        if reopened_bo:
            raise RiskRejectionError(
                f"cannot reopen single-coin stopped symbol(s) {reopened_bo} via breakout overlay on the same UTC trading day"
            )
        guard.validate_orders_for_submission(
            intents=sized_bo,
            nav_usd=state.equity_usd,
            now_utc=check_now,
            authenticated_account_id=verified_acct_id,
        )
        check_now_ms = int(check_now.timestamp() * 1000)
        next_full_hour_ms = ((check_now_ms // ONE_H_MS) + 2) * ONE_H_MS
        # Persist recoverable pending_breakout_entries BEFORE submitting orders so a mid-batch
        # crash or readback timeout never orphans a filled breakout long without SL/trail/TTL!
        for o_bo in bo_intents:
            c_meta = cand_by_sym[o_bo.symbol]
            est_px = o_bo.ask_price if o_bo.ask_price > 0.0 else o_bo.ref_price
            state.pending_breakout_entries[o_bo.symbol] = BreakoutPositionState(
                symbol=o_bo.symbol,
                bybit_symbol=o_bo.bybit_symbol,
                qty=o_bo.delta_qty,
                entry_price=est_px,
                peak_price=est_px,
                sl_price=est_px * (1.0 - bo_params.hard_sl_pct),
                opened_at_ms=check_now_ms,
                deadline_ms=check_now_ms + bo_params.max_hold_hours * ONE_H_MS,
                last_peak_check_ms=next_full_hour_ms,
                entry_oi_chg_7d=float(getattr(c_meta, "oi_chg_7d_coin", 0.0)),
                entry_prem_24h_bps=float(getattr(c_meta, "prem_24h_bps", 0.0)),
            )
        atomic_write_json(state_path, state.to_dict())

        if mode == ExecutionMode.LIVE_SMALL:
            assert live_broker is not None
            eff_chase = chase_policy
            eff_bbo_fetcher = bbo_fetcher
            if eff_chase is None and online_mode:
                eff_chase = PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=3.0, fallback_to_ioc=True)
            if eff_chase is not None and eff_bbo_fetcher is None and online_mode:
                def _fetch_bo_chase_bbo(syms: Sequence[str]) -> Mapping[str, Tuple[float, float]]:
                    sub_map = {s: bo_bybit_map.get(s, s) for s in syms}
                    _, fresh = fetch_bybit_instruments_and_bbo(tuple(syms), sub_map)
                    return fresh
                eff_bbo_fetcher = _fetch_bo_chase_bbo
            pre_wave_bo_cb = None
            if eff_chase is not None:
                bo_canon_chase = dict(bo_canon_by_bb)

                def _check_bo_intraday_risk_before_wave(fresh_bbo: Mapping[str, Tuple[float, float]]) -> None:
                    live_eq_w, live_pos_w = live_broker.fetch_account_equity_and_positions(
                        bo_canon_chase, reject_unmanaged=False
                    )
                    prev_pos_w = state.positions
                    for s_w, p_w in live_pos_w.items():
                        if s_w in prev_pos_w:
                            p_w.day_ref_price = prev_pos_w[s_w].day_ref_price
                            p_w.stopped_today = prev_pos_w[s_w].stopped_today
                        elif s_w in state.daily_ref_prices and state.daily_ref_prices[s_w] > 0.0:
                            p_w.day_ref_price = state.daily_ref_prices[s_w]
                        elif p_w.entry_price > 0.0:
                            p_w.day_ref_price = p_w.entry_price
                    state.equity_usd = live_eq_w
                    state.positions = live_pos_w
                    if live_eq_w > state.peak_equity_usd:
                        state.peak_equity_usd = live_eq_w
                    if live_eq_w > state.day_peak_equity_usd:
                        state.day_peak_equity_usd = live_eq_w
                    _reconcile_breakout_positions_with_holdings(
                        state,
                        int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000),
                        bo_params.symbol_cooldown_hours,
                        hard_sl_pct=bo_params.hard_sl_pct,
                        min_qty_by_sym=bo_min_q,
                        clear_unfilled_pending=False,
                    )
                    merged_bbo = {**bo_snap.live_bbo, **fresh_bbo}
                    dec_w = guard.evaluate_intraday_risk(state, merged_bbo)
                    if dec_w.latch_pause or dec_w.action != "ok":
                        if dec_w.latch_pause:
                            state.paused = True
                            state.pause_reason = dec_w.pause_reason
                        atomic_write_json(state_path, state.to_dict())
                        live_broker.cancel_all_open_orders()
                        raise RiskRejectionError(
                            f"Breakout PostOnly chase aborted: intraday risk triggered ({dec_w.action}: {dec_w.pause_reason or dec_w.triggered_symbols})"
                        )

                pre_wave_bo_cb = _check_bo_intraday_risk_before_wave

            bo_fills = live_broker.submit_orders(
                sized_bo,
                bo_snap.instruments,
                now_utc,
                state.equity_usd,
                audit_ledger_path=ledger_path,
                chase_policy=eff_chase,
                bbo_fetcher=eff_bbo_fetcher,
                sleep_fn=sleep_fn,
                pre_wave_risk_check=pre_wave_bo_cb,
            )
            for f in bo_fills:
                if f.qty > 0.0 and f.fee_usd is not None and math.isfinite(float(f.fee_usd)):
                    state.cumulative_fees_usd += float(f.fee_usd)
            prev_pos_post = state.positions
            post_eq, post_pos = live_broker.fetch_account_equity_and_positions(
                bo_canon_by_bb, reject_unmanaged=False
            )
            for s_p, p_p in post_pos.items():
                if s_p in prev_pos_post:
                    p_p.day_ref_price = prev_pos_post[s_p].day_ref_price
                    p_p.stopped_today = prev_pos_post[s_p].stopped_today
                elif s_p in state.daily_ref_prices and state.daily_ref_prices[s_p] > 0.0:
                    p_p.day_ref_price = state.daily_ref_prices[s_p]
                elif p_p.entry_price > 0.0:
                    p_p.day_ref_price = p_p.entry_price
            state.equity_usd = post_eq
            state.positions = post_pos
            if post_eq > state.peak_equity_usd:
                state.peak_equity_usd = post_eq
            if post_eq > state.day_peak_equity_usd:
                state.day_peak_equity_usd = post_eq
        else:
            bo_fills = ShadowBroker().execute_intents(state, sized_bo, check_now, reset_day_refs=False)
            for f_sh in bo_fills:
                if f_sh.qty > 0.0:
                    state.intraday_funding_settled_rates.pop(f_sh.symbol, None)
                    for dv in state.funding_settled_by_day.values():
                        dv.pop(f_sh.symbol, None)
            if state.funding_epoch_start_ms is None and any(abs(p.qty) > 1e-12 for p in state.positions.values()):
                state.funding_epoch_start_ms = check_now_ms
                state.last_funding_settled_ms = check_now_ms

        admitted_bo_set = frozenset({"New", "PartiallyFilled", "Filled", "Untriggered"})
        has_resting_bo = any(
            f.order_status in ("New", "PartiallyFilled", "Untriggered", "CancelUnconfirmed")
            for f in bo_fills
        )
        _reconcile_breakout_positions_with_holdings(
            state,
            check_now_ms,
            bo_params.symbol_cooldown_hours,
            hard_sl_pct=bo_params.hard_sl_pct,
            min_qty_by_sym=bo_min_q,
            clear_unfilled_pending=(not has_resting_bo),
        )
        failed_bo = [f for f in bo_fills if f.order_status not in admitted_bo_set]
    else:
        failed_bo = []

    if not failed_bo:
        state.last_breakout_scan_4h_ms = bo_snap.last_closed_4h_bar_ms
    atomic_write_json(state_path, state.to_dict())

    confirmed_bo = [f for f in bo_fills if f.qty > 0.0]
    bo_receipt = {
        "event": "breakout_overlay_scan",
        "timestamp_utc": check_now.isoformat(),
        "mode": mode.value,
        "profile": profile.value,
        "bar_ts_ms": bo_eval.bar_ts_ms,
        "bar_close_utc": bo_eval.bar_close_utc,
        "btc_close": round(bo_eval.btc_close, 2),
        "btc_ema20d": round(bo_eval.btc_ema20d, 2),
        "btc_regime_ok": bo_eval.btc_regime_ok,
        "eligible_alt_symbols": bo_eval.eligible_symbol_count,
        "candidates_count": len(bo_eval.candidates),
        "top_candidates": [
            {
                "symbol": c.symbol,
                "oi_chg_7d_pct": round(c.oi_chg_7d_coin * 100.0, 2),
                "prem_24h_bps": round(c.prem_24h_bps, 2),
                "breakout_bps": round(c.breakout_bps, 2),
            }
            for c in bo_eval.candidates[:5]
        ],
        "orders_submitted": len(bo_fills),
        "confirmed_fills_count": len(confirmed_bo),
        "active_breakout_positions": sorted(state.breakout_positions.keys()),
        "equity_usd": round(state.equity_usd, 4),
    }
    append_jsonl(ledger_path, bo_receipt)
    return bo_receipt


def _execute_rebalance_under_lock(
    state_dir: str,
    state_path: str,
    ledger_path: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    initial_nav_usd: float,
    guard: RiskGuard,
    snap: LiveMarketSnapshot,
    force_same_day: bool,
    now_utc: Optional[datetime.datetime],
    live_broker: Optional[BybitV5LiveSmallBroker],
    online_mode: bool = False,
    chase_policy: Optional[PostOnlyChasePolicy] = None,
    bbo_fetcher: Optional[Callable[[Sequence[str]], Mapping[str, Tuple[float, float]]]] = None,
    sleep_fn: Optional[Callable[[float], None]] = None,
    bo_snap: Optional[Breakout4hOverlaySnapshot] = None,
) -> dict:
    state = load_or_init_state(state_dir, mode, profile, initial_nav_usd)
    if state.paused:
        raise RiskRejectionError(
            f"runtime paused ({state.pause_reason}); manual review and reset required"
        )

    # Re-read current UTC time AFTER snapshot fetch so slow/stalled fetches cannot bypass staleness checks.
    eval_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
    guard.validate_activation(
        eval_now,
        state.equity_usd,
        allow_nav_above_cap_for_reduce_only=(mode == ExecutionMode.LIVE_SMALL),
    )
    data_age_sec = (eval_now - snap.fetched_at_utc).total_seconds()
    snap_day_utc = datetime.datetime.fromtimestamp(
        snap.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%d")

    active_day = state.daily_refs_day_utc or state.last_rebalance_day_utc
    is_same_trading_day = active_day is None or active_day == snap_day_utc
    if state.halved_today and is_same_trading_day:
        raise RiskRejectionError(
            f"emergency halve already completed for {snap_day_utc}; cannot restore risk until next UTC day"
        )

    if state.last_rebalance_day_utc == snap_day_utc and not force_same_day:
        if mode == ExecutionMode.SHADOW:
            # Mark-to-market live prices only (never re-accrue 24h funding on same-day skip),
            # and atomically persist updated peaks/marks so monitor tracks true observed intraday DD.
            ShadowBroker().mark_to_market(state, snap.live_bbo, funding_rates_since_last=None)
            atomic_write_json(state_path, state.to_dict())
        receipt = {
            "event": "rebalance_skipped_idempotent",
            "timestamp_utc": eval_now.isoformat(),
            "signal_day_utc": snap_day_utc,
            "mode": mode.value,
            "profile": profile.value,
            "spec_sha256": spec_sha256(profile),
            "equity_usd": round(state.equity_usd, 4),
        }
        append_jsonl(ledger_path, receipt)
        bo_rec = _execute_breakout_overlay_scan_under_lock(
            state=state,
            state_path=state_path,
            ledger_path=ledger_path,
            mode=mode,
            profile=profile,
            guard=guard,
            bo_snap=bo_snap,
            force_same_bar=force_same_day,
            now_utc=now_utc,
            live_broker=live_broker,
            online_mode=online_mode,
            chase_policy=chase_policy,
            bbo_fetcher=bbo_fetcher,
            sleep_fn=sleep_fn,
        )
        if bo_rec is not None:
            receipt["breakout_overlay"] = bo_rec
        return receipt

    if is_full_market_oi_mom_profile(profile) and state.last_rebalance_day_utc is not None and not force_same_day:
        fm = full_market_oi_mom_params(profile)
        last_d = datetime.date.fromisoformat(state.last_rebalance_day_utc)
        snap_d = datetime.date.fromisoformat(snap_day_utc)
        days_since = (snap_d - last_d).days
        if 0 < days_since < fm.rebalance_cadence_days:
            if mode == ExecutionMode.SHADOW:
                _settle_shadow_funding_and_mtm(state, snap, eval_now, online_mode=online_mode)
                _advance_daily_risk_anchors_for_new_day(state, snap_day_utc, snap.live_bbo)
                atomic_write_json(state_path, state.to_dict())
            else:
                broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
                live_broker = broker
                broker.verify_account_identity(
                    eval_now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True
                )
                _, skip_canon_by_bb = _build_symbol_maps(
                    profile,
                    state,
                    tuple(
                        dict.fromkeys(
                            (
                                *snap.instruments.keys(),
                                *state.positions.keys(),
                                *state.breakout_positions.keys(),
                                *state.pending_breakout_entries.keys(),
                            )
                        )
                    ),
                )
                prev_positions = state.positions
                live_eq, live_pos = broker.fetch_account_equity_and_positions(
                    skip_canon_by_bb, reject_unmanaged=False
                )
                if state.daily_refs_day_utc == snap_day_utc:
                    for sym, pos in live_pos.items():
                        if sym in prev_positions:
                            pos.day_ref_price = prev_positions[sym].day_ref_price
                            pos.stopped_today = prev_positions[sym].stopped_today
                        elif sym in state.daily_ref_prices and state.daily_ref_prices[sym] > 0.0:
                            pos.day_ref_price = state.daily_ref_prices[sym]
                        elif pos.entry_price > 0.0:
                            pos.day_ref_price = pos.entry_price
                state.equity_usd = live_eq
                state.positions = live_pos
                if live_eq > state.peak_equity_usd:
                    state.peak_equity_usd = live_eq
                if state.daily_refs_day_utc == snap_day_utc and live_eq > state.day_peak_equity_usd:
                    state.day_peak_equity_usd = live_eq
                _advance_daily_risk_anchors_for_new_day(state, snap_day_utc, snap.live_bbo)
                atomic_write_json(state_path, state.to_dict())
            next_rebal = (last_d + datetime.timedelta(days=fm.rebalance_cadence_days)).isoformat()
            receipt = {
                "event": "rebalance_skipped_cadence",
                "timestamp_utc": eval_now.isoformat(),
                "signal_day_utc": snap_day_utc,
                "last_rebalance_day_utc": state.last_rebalance_day_utc,
                "days_since_rebalance": days_since,
                "rebalance_cadence_days": fm.rebalance_cadence_days,
                "next_rebalance_day_utc": next_rebal,
                "mode": mode.value,
                "profile": profile.value,
                "spec_sha256": spec_sha256(profile),
                "equity_usd": round(state.equity_usd, 4),
                "cumulative_funding_usd": round(state.cumulative_funding_usd, 4),
                "daily_refs_day_utc": state.daily_refs_day_utc,
            }
            append_jsonl(ledger_path, receipt)
            bo_rec = _execute_breakout_overlay_scan_under_lock(
                state=state,
                state_path=state_path,
                ledger_path=ledger_path,
                mode=mode,
                profile=profile,
                guard=guard,
                bo_snap=bo_snap,
                force_same_bar=force_same_day,
                now_utc=now_utc,
                live_broker=live_broker,
                online_mode=online_mode,
                chase_policy=chase_policy,
                bbo_fetcher=bbo_fetcher,
                sleep_fn=sleep_fn,
            )
            if bo_rec is not None:
                receipt["breakout_overlay"] = bo_rec
            return receipt

    snap_all_syms = tuple(
        dict.fromkeys(
            (
                *snap.series_by_symbol.keys(),
                *snap.instruments.keys(),
                *state.positions.keys(),
                *state.breakout_positions.keys(),
                *state.pending_breakout_entries.keys(),
            )
        )
    )
    bybit_map, canon_by_bb = _build_symbol_maps(profile, state, snap_all_syms)

    verified_acct_id: Optional[str] = None
    cancelled_open_orders = 0
    if mode == ExecutionMode.LIVE_SMALL:
        broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
        live_broker = broker
        # Bind live API key identity to signed envelope before any cancellation or order mutation.
        verified_acct_id = broker.verify_account_identity(
            eval_now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True
        )
        # Cancel stale open PostOnly orders and verify zero remain BEFORE reading live positions.
        cancelled_open_orders = broker.cancel_all_open_orders()
        prev_positions = state.positions
        live_eq, live_pos = broker.fetch_account_equity_and_positions(
            canon_by_bb, reject_unmanaged=True
        )
        # Distinguish genuine first-ever live initialization from retry after an incomplete first rebalance!
        is_first_live_init = (
            (not state.live_initialized)
            and state.last_rebalance_day_utc is None
            and state.daily_refs_day_utc is None
        )
        # Preserve same-day stop baselines & stopped flags during phase-2 or --force-same-day syncs!
        if state.daily_refs_day_utc == snap_day_utc:
            for sym, pos in live_pos.items():
                if sym in prev_positions:
                    pos.day_ref_price = prev_positions[sym].day_ref_price
                    pos.stopped_today = prev_positions[sym].stopped_today
                elif sym in state.daily_ref_prices and state.daily_ref_prices[sym] > 0.0:
                    pos.day_ref_price = state.daily_ref_prices[sym]
                elif pos.entry_price > 0.0:
                    pos.day_ref_price = pos.entry_price
        state.equity_usd = live_eq
        state.positions = live_pos
        # Prune any latched stops/halve targets that live exchange reconciliation confirms are already satisfied;
        # fail closed BEFORE generating any rebalance orders if any risk exit is still uncompleted!
        if state.pending_coin_stops:
            still_open: list[str] = []
            for s in state.pending_coin_stops:
                if s in live_pos and abs(live_pos[s].qty) > 1e-12:
                    still_open.append(s)
                elif s not in state.stopped_symbols_today:
                    state.stopped_symbols_today.append(s)
            state.pending_coin_stops = still_open
        if state.halve_target_abs_qty:
            halve_done = True
            for sym, tgt in state.halve_target_abs_qty.items():
                rem_q = abs(live_pos[sym].qty) if sym in live_pos else 0.0
                excess = rem_q - tgt
                if excess > 1e-9:
                    inst = snap.instruments.get(sym)
                    if inst is None:
                        halve_done = False
                    elif round_qty_down(excess, inst.qty_step) >= inst.min_order_qty:
                        halve_done = False
            if halve_done:
                state.halved_today = True
                state.halve_target_abs_qty = {}
        if state.pending_coin_stops:
            raise RiskRejectionError(
                f"pending single-coin stops {state.pending_coin_stops} must finish via monitor before rebalancing"
            )
        if state.halve_target_abs_qty:
            raise RiskRejectionError(
                f"pending emergency halve {sorted(state.halve_target_abs_qty.keys())} must finish via monitor before rebalancing"
            )
        if state.halved_today and is_same_trading_day:
            atomic_write_json(state_path, state.to_dict())
            raise RiskRejectionError(
                f"emergency halve completed for {snap_day_utc}; cannot restore risk until next UTC day"
            )
        if is_first_live_init:
            state.peak_equity_usd = live_eq
            state.day_peak_equity_usd = live_eq
            state.live_initialized = True
        else:
            state.live_initialized = True
            if live_eq > state.peak_equity_usd:
                state.peak_equity_usd = live_eq
            if live_eq > state.day_peak_equity_usd:
                state.day_peak_equity_usd = live_eq
        guard.validate_activation(eval_now, state.equity_usd, authenticated_account_id=verified_acct_id)
    else:
        _settle_shadow_funding_and_mtm(state, snap, eval_now, online_mode=online_mode)
        if state.pending_coin_stops:
            state.pending_coin_stops = [
                s for s in state.pending_coin_stops if s in state.positions and abs(state.positions[s].qty) > 1e-12
            ]
        if state.pending_coin_stops:
            raise RiskRejectionError(
                f"pending single-coin stops {state.pending_coin_stops} must finish via monitor before rebalancing"
            )
        if state.halve_target_abs_qty:
            raise RiskRejectionError(
                f"pending emergency halve {sorted(state.halve_target_abs_qty.keys())} must finish via monitor before rebalancing"
            )
        if state.halved_today and is_same_trading_day:
            atomic_write_json(state_path, state.to_dict())
            raise RiskRejectionError(
                f"emergency halve completed for {snap_day_utc}; cannot restore risk until next UTC day"
            )

    active_breakout_syms: set[str] = set()
    if is_dual_sleeve_breakout_profile(profile):
        bo_p_reb = dual_sleeve_breakout_params(profile)
        _reconcile_breakout_positions_with_holdings(
            state,
            int(eval_now.timestamp() * 1000),
            bo_p_reb.symbol_cooldown_hours,
            hard_sl_pct=bo_p_reb.hard_sl_pct,
            clear_unfilled_pending=(mode == ExecutionMode.LIVE_SMALL),
        )
        active_breakout_syms = set(state.breakout_positions.keys())

    # Current live weights relative to equity (excluding preserved Sleeve B breakout slots)
    prev_live_w: Optional[Dict[str, float]] = None
    if state.positions and state.equity_usd > 0.0:
        prev_live_w = {
            s: (p.qty * p.last_mark_price) / state.equity_usd
            for s, p in state.positions.items()
            if abs(p.qty) > 1e-12 and s not in active_breakout_syms
        }
        if not prev_live_w:
            prev_live_w = None

    # For micro-10c and full-market profiles, verify live instrument lotSize/minNotional tradability
    # at current equity BEFORE selecting Top-K so untradable step-size coins are filtered out cleanly!
    micro_tradable: Optional[set[str]] = None
    min_weight_by_sym: Optional[Dict[str, float]] = None
    if is_micro_10c_profile(profile) or is_full_market_oi_mom_profile(profile):
        eff_max_gross, eff_max_coin_w, _, _ = guard.effective_order_limits(state.equity_usd)
        if is_micro_10c_profile(profile):
            leg_w = min(
                eff_max_coin_w,
                (min(eff_max_gross, micro_10c_target_gross(profile)) * 0.5) / MICRO_10C_TOP_K,
            )
        else:
            fm = full_market_oi_mom_params(profile)
            leg_w = min(
                eff_max_coin_w,
                (min(eff_max_gross, fm.target_gross_leverage) * 0.5) / fm.top_k_per_side,
            )
        leg_usd = state.equity_usd * leg_w
        micro_tradable = set()
        min_weight_map: Dict[str, float] = {}
        for sym in snap.series_by_symbol:
            if sym in active_breakout_syms:
                continue
            inst = snap.instruments.get(sym)
            bbo = snap.live_bbo.get(sym)
            if inst is None or inst.status != "Trading" or bbo is None:
                continue
            bid, ask = bbo
            if not (math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid):
                continue
            mid = 0.5 * (bid + ask)
            q_down = round_qty_down(leg_usd / mid, inst.qty_step)
            w_min = min_tradable_weight_for_instrument(inst, mid, state.equity_usd)
            if (
                q_down >= inst.min_order_qty
                and (q_down * mid) >= inst.min_notional_usd
                and w_min is not None
                and w_min <= leg_w
            ):
                micro_tradable.add(sym)
                min_weight_map[sym] = w_min
        if is_full_market_oi_mom_profile(profile):
            min_weight_by_sym = min_weight_map

    same_day_stopped_rebal: set[str] = set()
    if is_same_trading_day:
        same_day_stopped_rebal = set(state.stopped_symbols_today) | {
            s for s, p in state.positions.items() if p.stopped_today
        }

    try:
        sig_res = compute_target_weights(
            series_by_symbol=snap.series_by_symbol,
            profile=profile,
            prev_ema_weights_a=state.ema_weights_a or None,
            prev_ema_weights_tsmom=state.ema_weights_tsmom or None,
            prev_live_weights=prev_live_w,
            apply_deadband=(prev_live_w is not None),
            limits=guard.limits,
            tradable_symbols=micro_tradable,
            min_weight_by_symbol=min_weight_by_sym,
            banned_symbols=(same_day_stopped_rebal or None),
        )
    except ValueError as exc:
        raise RiskRejectionError(str(exc)) from exc

    intents = build_rebalance_intents(
        target_weights=sig_res.target_weights,
        state=state,
        live_bbo=snap.live_bbo,
        instruments=snap.instruments,
        bybit_map=bybit_map,
        preserved_symbols=active_breakout_syms,
    )
    deferred_increase_orders = 0
    if mode == ExecutionMode.LIVE_SMALL:
        max_gross, max_coin_w, max_order_usd, max_slip_bps = guard.effective_order_limits(state.equity_usd)
        intents = split_intents_to_max_order_usd(
            intents, snap.instruments, max_order_usd, max_slippage_bps=max_slip_bps
        )
        # Worst-case partial-fill check: if submitting increases alongside unexecuted reduces could
        # breach gross or single-coin caps, submit ONLY reduce-only orders in this pass (reduce-first)!
        worst_case_w = compute_post_rebalance_weights(
            state, intents, snap.live_bbo, worst_case_partial_fill=True
        )
        worst_gross = sum(abs(w) for w in worst_case_w.values())
        worst_coin = max((abs(w) for w in worst_case_w.values()), default=0.0)
        if worst_gross > max_gross + 1e-5 or worst_coin > max_coin_w + 1e-6:
            reduce_only_intents = [o for o in intents if o.reduce_only]
            deferred_increase_orders = len(intents) - len(reduce_only_intents)
            if not reduce_only_intents:
                # No reduces exist to free headroom; fail closed via validate_rebalance_batch!
                post_weights = worst_case_w
            else:
                intents = reduce_only_intents
                post_weights = compute_post_rebalance_weights(
                    state, intents, snap.live_bbo, worst_case_partial_fill=True
                )
        else:
            post_weights = worst_case_w
    else:
        post_weights = compute_post_rebalance_weights(state, intents, snap.live_bbo)

    # Re-read wall clock right before pre-trade gate in live mode so staleness covers reconciliation too.
    check_now = now_utc if now_utc is not None else datetime.datetime.now(tz=datetime.timezone.utc)
    data_age_sec = (check_now - snap.fetched_at_utc).total_seconds()

    guard.validate_rebalance_batch(
        state=state,
        target_weights=sig_res.target_weights,
        intents=intents,
        data_age_sec=data_age_sec,
        valid_symbol_count=sig_res.valid_symbol_count,
        now_utc=check_now,
        post_rebalance_weights=post_weights,
        authenticated_account_id=verified_acct_id,
        signal_day_utc=sig_res.signal_day_utc,
    )

    if mode == ExecutionMode.LIVE_SMALL:
        assert live_broker is not None
        # Persist daily risk anchors & live mid ref prices ONCE per new UTC trading day BEFORE
        # submitting orders so newly opened positions inherit true daily stop baselines and
        # phase-2 completions on the same day never wipe intraday peaks/halve flags.
        if state.daily_refs_day_utc != sig_res.signal_day_utc:
            state.day_peak_equity_usd = state.equity_usd
            state.halved_today = False
            state.halve_target_abs_qty = {}
            state.pending_coin_stops = []
            state.stopped_symbols_today = []
            state.daily_refs_day_utc = sig_res.signal_day_utc
            state.daily_ref_prices = {
                sym: 0.5 * (bbo[0] + bbo[1])
                for sym, bbo in snap.live_bbo.items()
                if bbo[0] > 0.0 and bbo[1] > bbo[0]
            }
            for pos in state.positions.values():
                if pos.symbol in state.daily_ref_prices:
                    pos.last_mark_price = state.daily_ref_prices[pos.symbol]
                pos.day_ref_price = pos.last_mark_price
                pos.stopped_today = False
        atomic_write_json(state_path, state.to_dict())

        # Pass now_utc directly (None in live CLI -> live UTC re-read before EVERY /v5/order/create!),
        # and pass ledger_path so every accepted order_id & readback is fsynced immediately per order.
        eff_chase = chase_policy
        eff_bbo_fetcher = bbo_fetcher
        if eff_chase is None and online_mode:
            eff_chase = PostOnlyChasePolicy(
                max_post_only_attempts=3,
                wait_seconds=5.0,
                fallback_to_ioc=True,
            )
        if eff_chase is not None and eff_bbo_fetcher is None and online_mode:
            def _fetch_live_chase_bbo(syms: Sequence[str]) -> Mapping[str, Tuple[float, float]]:
                sub_map = {s: bybit_map.get(s, s) for s in syms}
                _, fresh_bbo = fetch_bybit_instruments_and_bbo(tuple(syms), sub_map)
                return fresh_bbo
            eff_bbo_fetcher = _fetch_live_chase_bbo
        pre_wave_risk_cb = None
        if eff_chase is not None:
            canon_by_bb_chase = dict(canon_by_bb)

            def _check_intraday_risk_before_wave(fresh_bbo: Mapping[str, Tuple[float, float]]) -> None:
                live_eq_w, live_pos_w = live_broker.fetch_account_equity_and_positions(
                    canon_by_bb_chase, reject_unmanaged=False
                )
                prev_pos_w = state.positions
                for s_w, p_w in live_pos_w.items():
                    if s_w in prev_pos_w:
                        p_w.day_ref_price = prev_pos_w[s_w].day_ref_price
                        p_w.stopped_today = prev_pos_w[s_w].stopped_today
                    elif s_w in state.daily_ref_prices and state.daily_ref_prices[s_w] > 0.0:
                        p_w.day_ref_price = state.daily_ref_prices[s_w]
                    elif p_w.entry_price > 0.0:
                        p_w.day_ref_price = p_w.entry_price
                state.equity_usd = live_eq_w
                state.positions = live_pos_w
                if live_eq_w > state.peak_equity_usd:
                    state.peak_equity_usd = live_eq_w
                if live_eq_w > state.day_peak_equity_usd:
                    state.day_peak_equity_usd = live_eq_w
                merged_bbo = {**snap.live_bbo, **fresh_bbo}
                dec_w = guard.evaluate_intraday_risk(state, merged_bbo)
                if dec_w.latch_pause or dec_w.action != "ok":
                    if dec_w.latch_pause:
                        state.paused = True
                        state.pause_reason = dec_w.pause_reason
                    atomic_write_json(state_path, state.to_dict())
                    live_broker.cancel_all_open_orders()
                    raise RiskRejectionError(
                        f"PostOnly chase aborted: intraday risk triggered ({dec_w.action}: {dec_w.pause_reason or dec_w.triggered_symbols})"
                    )

            pre_wave_risk_cb = _check_intraday_risk_before_wave
        fills = live_broker.submit_orders(
            intents,
            snap.instruments,
            now_utc,
            state.equity_usd,
            audit_ledger_path=ledger_path,
            chase_policy=eff_chase,
            bbo_fetcher=eff_bbo_fetcher,
            sleep_fn=sleep_fn,
            pre_wave_risk_check=pre_wave_risk_cb,
        )
        for f in fills:
            if f.qty > 0.0 and f.fee_usd is not None and math.isfinite(float(f.fee_usd)):
                state.cumulative_fees_usd += float(f.fee_usd)
        prev_pos_post = state.positions
        post_eq, post_pos = live_broker.fetch_account_equity_and_positions(
            canon_by_bb, reject_unmanaged=False
        )
        for s_p, p_p in post_pos.items():
            if s_p in prev_pos_post:
                p_p.day_ref_price = prev_pos_post[s_p].day_ref_price
                p_p.stopped_today = prev_pos_post[s_p].stopped_today
            elif s_p in state.daily_ref_prices and state.daily_ref_prices[s_p] > 0.0:
                p_p.day_ref_price = state.daily_ref_prices[s_p]
            elif p_p.entry_price > 0.0:
                p_p.day_ref_price = p_p.entry_price
        state.equity_usd = post_eq
        state.positions = post_pos
        if post_eq > state.peak_equity_usd:
            state.peak_equity_usd = post_eq
        if post_eq > state.day_peak_equity_usd:
            state.day_peak_equity_usd = post_eq
    else:
        was_flat_before = not any(abs(p.qty) > 1e-12 for p in state.positions.values())
        fills = ShadowBroker().execute_intents(state, intents, check_now, reset_day_refs=True)
        if state.daily_refs_day_utc != sig_res.signal_day_utc:
            state.daily_refs_day_utc = sig_res.signal_day_utc
            state.stopped_symbols_today = []
        exec_ms = int(check_now.timestamp() * 1000)
        if online_mode or (was_flat_before and any(abs(p.qty) > 1e-12 for p in state.positions.values())):
            state.funding_epoch_start_ms = exec_ms
            state.last_funding_settled_ms = exec_ms
            state.intraday_funding_settled_rates = {}
            state.funding_settled_by_day = {}

    # Advance EMA weights and last_rebalance_day_utc ONLY when all rebalance orders were admitted
    # (prevents double-EMA smoothing across reduce-first completions AND retries PostOnly auto-cancels).
    admitted_statuses = frozenset({"New", "PartiallyFilled", "Filled", "Untriggered"})
    failed_orders = [f for f in fills if f.order_status not in admitted_statuses]
    rebalance_complete = deferred_increase_orders == 0 and len(failed_orders) == 0
    if rebalance_complete:
        state.ema_weights_a = dict(sig_res.ema_weights_a)
        state.ema_weights_tsmom = dict(sig_res.ema_weights_tsmom)
        state.last_rebalance_day_utc = sig_res.signal_day_utc
    atomic_write_json(state_path, state.to_dict())

    long_gross = sum(w for w in sig_res.target_weights.values() if w > 0.0)
    short_gross = sum(-w for w in sig_res.target_weights.values() if w < 0.0)
    confirmed_fills = [f for f in fills if f.qty > 0.0]
    turnover_one_way = sum(f.notional_usd for f in confirmed_fills) / max(2.0 * state.equity_usd, 1e-9)
    fees_usd_cycle: Optional[float] = (
        None
        if any(f.fee_usd is None for f in confirmed_fills)
        else round(sum(float(f.fee_usd) for f in confirmed_fills if f.fee_usd is not None), 4)
    )

    top_longs = sorted(
        ((s, w) for s, w in sig_res.target_weights.items() if w > 0.0),
        key=lambda x: x[1],
        reverse=True,
    )[:5]
    top_shorts = sorted(
        ((s, w) for s, w in sig_res.target_weights.items() if w < 0.0),
        key=lambda x: x[1],
    )[:5]

    if deferred_increase_orders > 0:
        event_name = "rebalance_partial_reduce_first"
    elif failed_orders:
        event_name = "rebalance_incomplete_orders"
    else:
        event_name = "rebalance_executed"

    receipt = {
        "event": event_name,
        "timestamp_utc": check_now.isoformat(),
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
        "cancelled_open_orders": cancelled_open_orders,
        "deferred_increase_orders": deferred_increase_orders,
        "failed_orders_count": len(failed_orders),
        "orders_submitted": len(fills),
        "confirmed_fills_count": len(confirmed_fills),
        "turnover_one_way": round(turnover_one_way, 4),
        "fees_usd_cycle": fees_usd_cycle,
        "top_longs": [(s, round(w, 4)) for s, w in top_longs],
        "top_shorts": [(s, round(w, 4)) for s, w in top_shorts],
        "submitted_orders": [asdict(f) for f in fills],
        "fills": [asdict(f) for f in confirmed_fills],
    }
    append_jsonl(ledger_path, receipt)
    if rebalance_complete:
        bo_rec = _execute_breakout_overlay_scan_under_lock(
            state=state,
            state_path=state_path,
            ledger_path=ledger_path,
            mode=mode,
            profile=profile,
            guard=guard,
            bo_snap=bo_snap,
            force_same_bar=force_same_day,
            now_utc=now_utc,
            live_broker=live_broker,
            online_mode=online_mode,
            chase_policy=chase_policy,
            bbo_fetcher=bbo_fetcher,
            sleep_fn=sleep_fn,
        )
        if bo_rec is not None:
            receipt["breakout_overlay"] = bo_rec
    return receipt


def run_monitor_cycle(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    live_bbo: Optional[Dict[str, tuple[float, float]]] = None,
    instruments: Optional[Dict[str, InstrumentMeta]] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    now_utc: Optional[datetime.datetime] = None,
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
    funding_rates_since_last: Optional[Mapping[str, float]] = None,
    closed_1h_bars_by_sym: Optional[Mapping[str, Sequence[Tuple[int, float, float]]]] = None,
) -> dict:
    """Run intraday sentinel under exclusive state_dir lock."""
    with _state_dir_lock(state_dir):
        return _execute_monitor_under_lock(
            state_dir=state_dir,
            mode=mode,
            profile=profile,
            live_bbo=live_bbo,
            instruments=instruments,
            envelope=envelope,
            confirm_live_small=confirm_live_small,
            now_utc=now_utc,
            live_broker=live_broker,
            funding_rates_since_last=funding_rates_since_last,
            closed_1h_bars_by_sym=closed_1h_bars_by_sym,
        )


def _execute_monitor_under_lock(
    state_dir: str,
    mode: ExecutionMode,
    profile: StrategyProfile,
    live_bbo: Optional[Dict[str, tuple[float, float]]] = None,
    instruments: Optional[Dict[str, InstrumentMeta]] = None,
    envelope: Optional[LiveSmallEnvelope] = None,
    confirm_live_small: bool = False,
    now_utc: Optional[datetime.datetime] = None,
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
    funding_rates_since_last: Optional[Mapping[str, float]] = None,
    closed_1h_bars_by_sym: Optional[Mapping[str, Sequence[Tuple[int, float, float]]]] = None,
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
        limits=risk_limits_for_profile(profile),
        envelope=envelope,
        confirm_live_small=confirm_live_small,
    )
    mon_bybit_map, canon_by_bb = _build_symbol_maps(profile, state)
    cancelled_open_orders = 0

    def _sync_live_positions(broker: BybitV5LiveSmallBroker) -> None:
        live_eq, live_pos = broker.fetch_account_equity_and_positions(
            canon_by_bb, reject_unmanaged=False
        )
        prev_positions = state.positions
        for sym, pos in live_pos.items():
            if sym in prev_positions:
                pos.day_ref_price = prev_positions[sym].day_ref_price
                pos.stopped_today = prev_positions[sym].stopped_today
            elif sym in state.daily_ref_prices and state.daily_ref_prices[sym] > 0.0:
                pos.day_ref_price = state.daily_ref_prices[sym]
            elif pos.entry_price > 0.0:
                pos.day_ref_price = pos.entry_price
        state.equity_usd = live_eq
        state.positions = live_pos
        if live_eq > state.peak_equity_usd:
            state.peak_equity_usd = live_eq
        if live_eq > state.day_peak_equity_usd:
            state.day_peak_equity_usd = live_eq

    if mode == ExecutionMode.LIVE_SMALL:
        broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)
        live_broker = broker
        broker.verify_account_identity(now, state.equity_usd, allow_nav_above_cap_for_reduce_only=True)
        _sync_live_positions(broker)

    def _monitor_symbols_and_map() -> tuple[tuple[str, ...], Dict[str, str]]:
        cur_bybit_map, _ = _build_symbol_maps(profile, state)
        if is_full_market_oi_mom_profile(profile):
            return tuple(state.positions.keys()), cur_bybit_map
        full_syms = tuple(dict.fromkeys((*CANON_40_SYMBOLS, *state.positions.keys())))
        return full_syms, cur_bybit_map

    if live_bbo is not None and instruments is not None:
        fetched_insts, fetched_bbo = instruments, live_bbo
    elif live_bbo is not None:
        fetched_insts, fetched_bbo = {}, live_bbo
    else:
        mon_syms, mon_map = _monitor_symbols_and_map()
        fetched_insts, fetched_bbo = fetch_bybit_instruments_and_bbo(mon_syms, mon_map)

    # In Shadow mode, settle accrued intraday funding BEFORE risk evaluation and BEFORE any position exit
    # so intraday stopped/halved positions never drop their accrued holding-window funding!
    if mode == ExecutionMode.SHADOW:
        held_syms = [s for s, p in state.positions.items() if abs(p.qty) > 1e-12]
        intraday_fr: Optional[Dict[str, float]] = None
        fetched_by_day_per_sym: Dict[str, Dict[int, float]] = {}
        now_ms = int(now.timestamp() * 1000)
        if state.funding_epoch_start_ms is None and state.last_funding_settled_ms is not None:
            state.funding_epoch_start_ms = state.last_funding_settled_ms
        if funding_rates_since_last is not None:
            intraday_fr = {str(k): float(v) for k, v in funding_rates_since_last.items()}
        elif (
            live_bbo is None
            and held_syms
            and state.last_funding_settled_ms is not None
            and now_ms > state.last_funding_settled_ms
        ):
            intraday_fr = {}
            for sym in held_syms:
                bp_mon = state.breakout_positions.get(sym) or state.pending_breakout_entries.get(sym)
                pos_opened_mon = bp_mon.opened_at_ms if bp_mon is not None else 0
                sym_since_mon = max(state.last_funding_settled_ms, pos_opened_mon)
                if now_ms <= sym_since_mon:
                    intraday_fr[sym] = 0.0
                    continue
                by_day = fetch_bybit_funding_by_day_between(
                    state.positions[sym].bybit_symbol, sym_since_mon, now_ms
                )
                if by_day is None:
                    intraday_fr[sym] = float("nan")
                else:
                    fetched_by_day_per_sym[sym] = by_day
                    intraday_fr[sym] = sum(by_day.values())
        if intraday_fr is not None:
            ShadowBroker().mark_to_market(state, fetched_bbo, funding_rates_since_last=intraday_fr)
            if fetched_by_day_per_sym:
                for sym, by_day in fetched_by_day_per_sym.items():
                    for td, rate in by_day.items():
                        dk = str(td)
                        day_map = state.funding_settled_by_day.setdefault(dk, {})
                        day_map[sym] = day_map.get(sym, 0.0) + float(rate)
            else:
                # Accumulate across the entire funding epoch (do NOT wipe on UTC midnight!).
                for sym in held_syms:
                    if sym in intraday_fr:
                        state.intraday_funding_settled_rates[sym] = (
                            state.intraday_funding_settled_rates.get(sym, 0.0) + float(intraday_fr[sym])
                        )
            state.last_funding_settled_ms = max(state.last_funding_settled_ms or 0, now_ms)

    # Prune any latched pending_coin_stops whose live positions are already confirmed flat!
    if state.pending_coin_stops:
        still_open_mon: list[str] = []
        for s in state.pending_coin_stops:
            if s in state.positions and abs(state.positions[s].qty) > 1e-12:
                still_open_mon.append(s)
            elif s not in state.stopped_symbols_today:
                state.stopped_symbols_today.append(s)
        state.pending_coin_stops = still_open_mon

    mon_now_ms = int(now.timestamp() * 1000)
    eff_1h_bars: Dict[str, Sequence[Tuple[int, float, float]]] = (
        dict(closed_1h_bars_by_sym) if closed_1h_bars_by_sym is not None else {}
    )
    pending_1h_cursor_updates: Dict[str, int] = {}
    if is_dual_sleeve_breakout_profile(profile):
        bo_params_mon = dual_sleeve_breakout_params(profile)
        min_q_map = {s: inst.min_order_qty for s, inst in fetched_insts.items()}
        _reconcile_breakout_positions_with_holdings(
            state,
            mon_now_ms,
            bo_params_mon.symbol_cooldown_hours,
            hard_sl_pct=bo_params_mon.hard_sl_pct,
            min_qty_by_sym=min_q_map,
        )
        if closed_1h_bars_by_sym is None and live_bbo is None and state.breakout_positions:
            next_full_hour_ms = ((mon_now_ms // ONE_H_MS) + 1) * ONE_H_MS
            for sym_bp, bp in state.breakout_positions.items():
                if mon_now_ms >= bp.last_peak_check_ms:
                    since_ms = max(bp.opened_at_ms, bp.last_peak_check_ms - ONE_H_MS)
                    fetched_1h = fetch_closed_1h_bars_since(sym_bp, since_ms, now_utc=now)
                    if fetched_1h is not None:
                        eff_1h_bars[sym_bp] = fetched_1h
                        pending_1h_cursor_updates[sym_bp] = (
                            fetched_1h[-1][0] + 2 * ONE_H_MS if fetched_1h else next_full_hour_ms
                        )

    def _latch_and_persist_decision(dec: IntradayRiskDecision) -> None:
        dirty = False
        if pending_1h_cursor_updates and (not state.paused) and dec.action != "kill_switch_flatten":
            for sym_cur, next_cur in list(pending_1h_cursor_updates.items()):
                bp_cur = state.breakout_positions.get(sym_cur)
                if bp_cur is not None and bp_cur.last_peak_check_ms != next_cur:
                    bp_cur.last_peak_check_ms = next_cur
                    dirty = True
            pending_1h_cursor_updates.clear()
        if any(bp_p.pending_exit_reason is not None for bp_p in state.breakout_positions.values()):
            dirty = True
        if dec.latch_pause and (not state.paused or state.pause_reason != dec.pause_reason):
            state.paused = True
            state.pause_reason = dec.pause_reason
            dirty = True
        for o in dec.reduce_only_intents:
            if o.reason.startswith("single_coin_hard_stop") and o.symbol not in state.pending_coin_stops:
                state.pending_coin_stops.append(o.symbol)
                dirty = True
            elif o.reason.startswith("breakout_exit_"):
                dirty = True
        if dec.action == "emergency_halve" and (not state.halved_today):
            if not state.halve_target_abs_qty:
                targets = {
                    s: abs(p.qty) * 0.5 for s, p in state.positions.items() if abs(p.qty) > 1e-12
                }
                if targets:
                    state.halve_target_abs_qty = targets
                    dirty = True
            else:
                for s, p in state.positions.items():
                    if abs(p.qty) > 1e-12 and s not in state.halve_target_abs_qty:
                        state.halve_target_abs_qty[s] = abs(p.qty) * 0.5
                        dirty = True
        if dirty:
            atomic_write_json(state_path, state.to_dict())

    decision = guard.evaluate_intraday_risk(
        state, fetched_bbo, now_ms=mon_now_ms, closed_1h_bars_by_sym=eff_1h_bars
    )
    _latch_and_persist_decision(decision)

    # If a prior partial emergency halve has already reached all target residuals (e.g. filled out-of-band),
    # mark halved_today=True and clear targets cleanly.
    if (not state.halved_today) and state.halve_target_abs_qty and decision.action != "emergency_halve":
        if all(
            (abs(state.positions[s].qty) if s in state.positions else 0.0) <= tgt + 1e-9
            for s, tgt in state.halve_target_abs_qty.items()
        ):
            state.halved_today = True
            state.halve_target_abs_qty = {}

    # Always cancel resting open orders when paused / kill-switch is active — EVEN when current positions are empty!
    already_cancelled_all = False
    had_kill_switch_action = decision.action == "kill_switch_flatten"
    def _capture_new_halve_targets_if_active() -> None:
        if state.halve_target_abs_qty and not state.halved_today:
            added = False
            for s, p in state.positions.items():
                if abs(p.qty) > 1e-12 and s not in state.halve_target_abs_qty:
                    state.halve_target_abs_qty[s] = abs(p.qty) * 0.5
                    added = True
            if added:
                atomic_write_json(state_path, state.to_dict())

    if mode == ExecutionMode.LIVE_SMALL and (
        state.paused or decision.latch_pause or decision.action == "kill_switch_flatten"
    ):
        assert live_broker is not None
        cancelled_open_orders += live_broker.cancel_all_open_orders()
        already_cancelled_all = True
        # Re-sync positions in case a resting order partially filled just before cancel!
        _sync_live_positions(live_broker)
        _capture_new_halve_targets_if_active()
        decision = guard.evaluate_intraday_risk(
        state, fetched_bbo, now_ms=mon_now_ms, closed_1h_bars_by_sym=eff_1h_bars
    )
        _latch_and_persist_decision(decision)
        had_kill_switch_action = had_kill_switch_action or (decision.action == "kill_switch_flatten")

    fills = []
    residual_positions: Dict[str, float] = {}
    if decision.reduce_only_intents or decision.missing_bbo_symbols:
        if mode == ExecutionMode.LIVE_SMALL:
            assert live_broker is not None
            # Cancel resting PostOnly orders BEFORE flattening/halving/stopping so no new fill re-opens risk!
            # Loop handles newly filled stop symbols or escalation discovered during post-cancel reconciliation.
            cancelled_stop_syms: set[str] = set()
            if not already_cancelled_all:
                for _ in range(4):
                    if (
                        state.paused
                        or decision.latch_pause
                        or decision.action in ("kill_switch_flatten", "emergency_halve")
                    ):
                        cancelled_open_orders += live_broker.cancel_all_open_orders()
                        already_cancelled_all = True
                        _sync_live_positions(live_broker)
                        _capture_new_halve_targets_if_active()
                        decision = guard.evaluate_intraday_risk(
        state, fetched_bbo, now_ms=mon_now_ms, closed_1h_bars_by_sym=eff_1h_bars
    )
                        _latch_and_persist_decision(decision)
                        had_kill_switch_action = had_kill_switch_action or (
                            decision.action == "kill_switch_flatten"
                        )
                        break
                    if decision.action == "single_coin_stop":
                        needed = [
                            s
                            for s in dict.fromkeys((*decision.triggered_symbols, *decision.missing_bbo_symbols))
                            if s not in cancelled_stop_syms
                        ]
                        if not needed:
                            break
                        target_bbs = [mon_bybit_map.get(s, s) for s in needed]
                        cancelled_open_orders += live_broker.cancel_all_open_orders(bybit_symbols=target_bbs)
                        cancelled_stop_syms.update(needed)
                        _sync_live_positions(live_broker)
                        _capture_new_halve_targets_if_active()
                        decision = guard.evaluate_intraday_risk(
        state, fetched_bbo, now_ms=mon_now_ms, closed_1h_bars_by_sym=eff_1h_bars
    )
                        _latch_and_persist_decision(decision)
                        had_kill_switch_action = had_kill_switch_action or (
                            decision.action == "kill_switch_flatten"
                        )
                        continue
                    break

            if decision.reduce_only_intents:
                missing_exit_meta = any(o.symbol not in fetched_insts for o in decision.reduce_only_intents)
                if (not fetched_insts) or missing_exit_meta:
                    mon_syms, mon_map = _monitor_symbols_and_map()
                    fetched_insts, _ = fetch_bybit_instruments_and_bbo(mon_syms, mon_map)
                fills = live_broker.submit_orders(
                    decision.reduce_only_intents,
                    fetched_insts,
                    now_utc,
                    decision.equity_usd,
                    audit_ledger_path=ledger_path,
                    isolate_emergency_per_symbol=True,
                )
                for f in fills:
                    if f.qty > 0.0 and f.fee_usd is not None and math.isfinite(float(f.fee_usd)):
                        state.cumulative_fees_usd += float(f.fee_usd)
                # Read back actual live positions to confirm terminal fills before setting risk flags.
                _sync_live_positions(live_broker)

            if decision.action == "single_coin_stop":
                for sym in dict.fromkeys((*decision.triggered_symbols, *decision.missing_bbo_symbols)):
                    inst = fetched_insts.get(sym)
                    min_q = inst.min_order_qty if inst is not None else 1e-9
                    rem_q = abs(state.positions[sym].qty) if sym in state.positions else 0.0
                    if rem_q < max(min_q * 0.5, 1e-12):
                        if sym in state.positions:
                            state.positions[sym].stopped_today = True
                        if sym not in state.stopped_symbols_today:
                            state.stopped_symbols_today.append(sym)
                        if sym in state.pending_coin_stops:
                            state.pending_coin_stops.remove(sym)
                    else:
                        residual_positions[sym] = rem_q
            elif decision.action == "emergency_halve":
                stop_syms_in_batch = {
                    o.symbol for o in decision.reduce_only_intents if o.reason.startswith("single_coin_hard_stop")
                } | {s for s in decision.missing_bbo_symbols if s in state.pending_coin_stops}
                for sym in stop_syms_in_batch:
                    inst = fetched_insts.get(sym)
                    min_q = inst.min_order_qty if inst is not None else 1e-9
                    rem_q = abs(state.positions[sym].qty) if sym in state.positions else 0.0
                    if rem_q < max(min_q * 0.5, 1e-12):
                        if sym in state.positions:
                            state.positions[sym].stopped_today = True
                        if sym not in state.stopped_symbols_today:
                            state.stopped_symbols_today.append(sym)
                        if sym in state.pending_coin_stops:
                            state.pending_coin_stops.remove(sym)
                    else:
                        residual_positions[sym] = rem_q
                all_halved = True
                for sym, target_abs in state.halve_target_abs_qty.items():
                    inst = fetched_insts.get(sym)
                    rem_q = abs(state.positions[sym].qty) if sym in state.positions else 0.0
                    excess = rem_q - target_abs
                    still_tradable = (
                        (round_qty_down(excess, inst.qty_step) >= inst.min_order_qty)
                        if (inst is not None and excess > 1e-9)
                        else (excess > 1e-9)
                    )
                    if still_tradable:
                        all_halved = False
                        residual_positions[sym] = rem_q
                if all_halved:
                    state.halved_today = True
                    state.halve_target_abs_qty = {}
            elif decision.action == "kill_switch_flatten":
                for sym, pos in state.positions.items():
                    if abs(pos.qty) > 1e-12:
                        residual_positions[sym] = abs(pos.qty)
        else:
            sb = ShadowBroker()
            sb.mark_to_market(state, fetched_bbo)
            if decision.reduce_only_intents:
                fills = sb.execute_intents(state, decision.reduce_only_intents, now, reset_day_refs=False)
            for o in decision.reduce_only_intents:
                if o.reason.startswith("single_coin_hard_stop") and o.symbol in state.pending_coin_stops:
                    rem_q = abs(state.positions[o.symbol].qty) if o.symbol in state.positions else 0.0
                    if rem_q <= 1e-12:
                        state.pending_coin_stops.remove(o.symbol)
                        if o.symbol not in state.stopped_symbols_today:
                            state.stopped_symbols_today.append(o.symbol)
            if decision.action == "single_coin_stop":
                for sym in dict.fromkeys((*decision.triggered_symbols, *decision.missing_bbo_symbols)):
                    rem_q = abs(state.positions[sym].qty) if sym in state.positions else 0.0
                    if rem_q > 1e-12:
                        residual_positions[sym] = rem_q
            elif decision.action == "emergency_halve":
                all_halved = True
                for sym, target_abs in state.halve_target_abs_qty.items():
                    rem_q = abs(state.positions[sym].qty) if sym in state.positions else 0.0
                    if rem_q > target_abs + 1e-9:
                        all_halved = False
                        residual_positions[sym] = rem_q
                for sym in decision.missing_bbo_symbols:
                    if sym in state.pending_coin_stops and sym in state.positions and abs(state.positions[sym].qty) > 1e-12:
                        residual_positions[sym] = abs(state.positions[sym].qty)
                if all_halved:
                    state.halved_today = True
                    state.halve_target_abs_qty = {}
            elif decision.action == "kill_switch_flatten":
                for sym, pos in state.positions.items():
                    if abs(pos.qty) > 1e-12:
                        residual_positions[sym] = abs(pos.qty)
    else:
        if mode == ExecutionMode.SHADOW:
            ShadowBroker().mark_to_market(state, fetched_bbo)

    # Prune any latched stops whose positions are already confirmed flat (e.g. closed out-of-band during cancel).
    if state.pending_coin_stops:
        still_open_end: list[str] = []
        for s in state.pending_coin_stops:
            if s in state.positions and abs(state.positions[s].qty) > 1e-12:
                still_open_end.append(s)
            elif s not in state.stopped_symbols_today:
                state.stopped_symbols_today.append(s)
        state.pending_coin_stops = still_open_end

    if decision.latch_pause:
        state.paused = True
        state.pause_reason = decision.pause_reason

    if is_dual_sleeve_breakout_profile(profile):
        bo_p_end = dual_sleeve_breakout_params(profile)
        min_q_end = {s: inst.min_order_qty for s, inst in fetched_insts.items()}
        _reconcile_breakout_positions_with_holdings(
            state,
            mon_now_ms,
            bo_p_end.symbol_cooldown_hours,
            hard_sl_pct=bo_p_end.hard_sl_pct,
            min_qty_by_sym=min_q_end,
            clear_unfilled_pending=already_cancelled_all,
        )

    atomic_write_json(state_path, state.to_dict())
    confirmed_fills = [f for f in fills if f.qty > 0.0]
    monitor_fees_usd: Optional[float] = (
        None
        if any(f.fee_usd is None for f in confirmed_fills)
        else round(sum(float(f.fee_usd) for f in confirmed_fills if f.fee_usd is not None), 4)
    )
    receipt = {
        "event": "intraday_monitor",
        "timestamp_utc": now.isoformat(),
        "mode": mode.value,
        "profile": profile.value,
        "action": "kill_switch_flatten" if had_kill_switch_action else decision.action,
        "equity_usd": round(state.equity_usd, 4),
        "intraday_dd_pct": round(decision.intraday_dd_pct * 100.0, 4),
        "paused": state.paused,
        "pause_reason": state.pause_reason,
        "triggered_symbols": list(decision.triggered_symbols),
        "missing_bbo_symbols": list(decision.missing_bbo_symbols),
        "cancelled_open_orders": cancelled_open_orders,
        "orders_submitted": len(fills),
        "confirmed_fills_count": len(confirmed_fills),
        "fees_usd_cycle": monitor_fees_usd,
        "residual_positions": residual_positions,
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
    p.add_argument(
        "--postonly-attempts",
        type=int,
        default=3,
        help="LiveSmall rebalance PostOnly quote attempts before IOC fallback (default: 3)",
    )
    p.add_argument(
        "--postonly-wait-sec",
        type=float,
        default=5.0,
        help="Seconds to wait for resting PostOnly orders between chase waves (default: 5.0)",
    )
    p.add_argument(
        "--no-ioc-fallback",
        action="store_true",
        help="Disable final slippage-capped IOC fallback after PostOnly attempts",
    )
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
            cli_chase = (
                PostOnlyChasePolicy(
                    max_post_only_attempts=args.postonly_attempts,
                    wait_seconds=args.postonly_wait_sec,
                    fallback_to_ioc=not args.no_ioc_fallback,
                )
                if mode == ExecutionMode.LIVE_SMALL
                else None
            )
            res = run_rebalance_cycle(
                state_dir=args.state_dir,
                mode=mode,
                profile=profile,
                initial_nav_usd=args.nav_usd,
                envelope=env_obj,
                confirm_live_small=args.confirm_live_small,
                force_same_day=args.force_same_day,
                chase_policy=cli_chase,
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
