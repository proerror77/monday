"""Async LiveSmall & Shadow runtime, preflight, and emergency flatten CLI for Deep Wick."""

from __future__ import annotations

import argparse
import asyncio
import datetime
import fcntl
import json
import math
import os
import secrets
import signal
import sys
import time
from pathlib import Path
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from .bybit_v5 import (
    ALLOWED_BYBIT_WS_HOSTS,
    BYBIT_PUBLIC_LINEAR_WS_URL,
    ENTRY_LINK_PREFIX,
    EXIT_LINK_PREFIX,
    TP_LINK_PREFIX,
    BybitV5PrivateClient,
    BybitV5PublicClient,
    slice_qty_for_order_cap,
)
from .envelope import EnvelopeError, LiveSmallEnvelope, load_envelope, parse_iso_utc
from .spec import (
    SPEC_VERSION,
    DeepWickSpec,
    ExecutionMode,
    StrategyProfile,
    canonical_spec_dict,
    spec_for_profile,
    spec_sha256,
)
from .strategy import (
    ArmedEntryOrder,
    Bar1m,
    DeepWickEngine,
    InstrumentMeta,
    OpenPosition,
    RuntimeState,
    _O_DIRECTORY,
    _O_NOFOLLOW,
    append_jsonl,
    atomic_write_json,
    quantize_down,
    quantize_up,
    safe_read_text,
    utc_day_str,
    utc_iso_str,
)
from .ws_client import AsyncWebSocketClient, WebSocketError

# Pre-expiry wind-down windows so the runtime never leaves unmanaged positions after envelope expiry.
PRE_EXPIRY_ENTRY_STOP_SECONDS = 7200  # 2h before expiry: stop new entries & cancel resting entry quotes
PRE_EXPIRY_FLATTEN_SECONDS = 900      # 15m before expiry: actively flatten open positions while valid
RECONCILE_STALE_MS = 15_000           # Fail closed on new entries if account reconciliation lags >15s or errors


def _now_ms() -> int:
    return int(time.time() * 1000)


def _unique_link_id(prefix: str, tag: str = "") -> str:
    """Generate a guaranteed-unique <=36-char Bybit V5 orderLinkId (never wraps on modulo)."""
    clean_tag = "".join(ch for ch in tag if ch.isalnum())[:10]
    nonce = secrets.token_hex(8)
    base = f"{prefix}{clean_tag}-{nonce}" if clean_tag else f"{prefix}{nonce}"
    return base[:36]


def _acquire_state_lock(state_dir: Path):
    if state_dir.is_symlink():
        raise OSError(f"refusing to follow symlink state_dir: {state_dir}")
    state_dir.mkdir(parents=True, exist_ok=True)
    lock_path = state_dir / ".runtime.lock"
    dir_fd = os.open(state_dir, os.O_RDONLY | _O_DIRECTORY | _O_NOFOLLOW)
    try:
        fd = os.open(
            ".runtime.lock",
            os.O_RDWR | os.O_CREAT | _O_NOFOLLOW,
            0o600,
            dir_fd=dir_fd,
        )
    finally:
        os.close(dir_fd)
    fp = os.fdopen(fd, "a+", encoding="utf-8")
    try:
        fcntl.flock(fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError as exc:
        fp.close()
        raise RuntimeError(f"another deep_wick_live process holds {lock_path}") from exc
    return fp


def _account_exit_order_fill_on_pos(
    pos: OpenPosition,
    order_id: str,
    exec_qty: float,
    avg_px: float,
    *,
    is_taker: bool,
    qty_step: float,
) -> float:
    """Idempotently account cumulative order fills using exact delta(cumExecQty * cumAvgPrice)."""
    if not order_id:
        return 0.0
    prev_q = pos.exit_order_accounted_qty.get(order_id, 0.0)
    prev_notional = pos.exit_order_accounted_notional_usd.get(order_id, 0.0)
    if order_id not in pos.exit_order_accounted_qty:
        pos.exit_order_accounted_qty[order_id] = prev_q
    if order_id not in pos.exit_order_accounted_notional_usd:
        pos.exit_order_accounted_notional_usd[order_id] = prev_notional
    if not (math.isfinite(exec_qty) and exec_qty > prev_q and math.isfinite(avg_px) and avg_px > 0.0):
        return 0.0
    delta_q = exec_qty - prev_q
    available_to_account = pos.qty + pos.unattributed_closed_qty
    applied_q = min(delta_q, available_to_account) if available_to_account > 0.0 else 0.0
    if applied_q <= 0.0:
        return 0.0
    target_cum_notional = exec_qty * avg_px
    raw_delta_notional = max(0.0, target_cum_notional - prev_notional)
    exit_notional = (
        raw_delta_notional
        if applied_q >= delta_q - 1e-12
        else raw_delta_notional * (applied_q / delta_q)
    )
    fee_rate = 0.00055 if is_taker else 0.0002
    entry_cost = applied_q * pos.entry_price
    fee = entry_cost * 0.0002 + exit_notional * fee_rate
    pos.cum_closed_qty += applied_q
    pos.cum_entry_cost_closed_usd += entry_cost
    pos.cum_exit_notional_usd += exit_notional
    pos.cum_exit_fee_usd += fee
    # Conservation invariant: pos.qty + pos.unattributed_closed_qty + pos.cum_closed_qty == Q_opened.
    absorbed = min(applied_q, pos.unattributed_closed_qty)
    rem_unattr = pos.unattributed_closed_qty - absorbed
    pos.unattributed_closed_qty = 0.0 if rem_unattr <= qty_step * 0.25 else rem_unattr
    net_qty_dec = applied_q - absorbed
    rem = pos.qty - net_qty_dec
    pos.qty = 0.0 if rem <= qty_step * 0.25 else rem
    pos.exit_order_accounted_qty[order_id] = prev_q + applied_q
    pos.exit_order_accounted_notional_usd[order_id] = prev_notional + exit_notional
    return applied_q


def _load_or_init_state(state_dir: Path, profile: StrategyProfile, mode: ExecutionMode) -> RuntimeState:
    state_path = state_dir / "state.json"
    if state_path.exists() or state_path.is_symlink():
        raw = json.loads(safe_read_text(state_path))
        st = RuntimeState.from_dict(raw)
        if st.profile != profile.value:
            raise EnvelopeError(f"state.json profile '{st.profile}' != requested '{profile.value}'")
        if st.mode != mode.value:
            raise EnvelopeError(
                f"state.json mode '{st.mode}' != requested '{mode.value}'; use a separate state_dir per mode"
            )
        return st
    now_ms = _now_ms()
    return RuntimeState(
        profile=profile.value,
        mode=mode.value,
        day_utc=utc_day_str(now_ms),
        started_at_utc=utc_iso_str(now_ms),
    )


def _build_status_payload(
    engine: DeepWickEngine,
    spec: DeepWickSpec,
    now_ms: int,
    cb_active: bool,
    cb_reason: Optional[str],
    cb_metrics: Mapping[str, float],
) -> Dict[str, Any]:
    st = engine.state
    day_pnl = st.equity_usd - st.day_start_equity_usd if st.day_start_equity_usd > 0 else 0.0
    dd_pct = (
        max(0.0, 1.0 - st.equity_usd / st.peak_equity_usd) * 100.0 if st.peak_equity_usd > 0 else 0.0
    )
    ok_warm, warm_counts = engine.is_warmed_up(now_ms)
    open_notional = 0.0
    open_pos_summary: Dict[str, Any] = {}
    for sym, pos in sorted(st.open_positions.items()):
        tq = engine.tickers.get(sym)
        mark = tq.last_px if (tq is not None and tq.last_px > 0) else pos.entry_price
        notional = pos.qty * mark
        open_notional += notional
        open_pos_summary[sym] = {
            "qty": pos.qty,
            "entry_price": pos.entry_price,
            "mark_price": mark,
            "notional_usd": round(notional, 2),
            "tp_price": pos.tp_price,
            "sl_price": round(pos.sl_price, 6),
            "tp_order_id": pos.tp_order_id,
            "age_sec": max(0, (now_ms - pos.opened_at_ms) // 1000),
            "ttl_left_sec": max(0, (pos.deadline_ms - now_ms) // 1000),
        }

    return {
        "schema": SPEC_VERSION,
        "profile": spec.profile,
        "spec_sha256": spec_sha256(StrategyProfile(spec.profile)),
        "mode": st.mode,
        "updated_utc": utc_iso_str(now_ms),
        "started_at_utc": st.started_at_utc,
        "day_utc": st.day_utc,
        "equity_usd": round(st.equity_usd, 4),
        "available_balance_usd": round(st.available_balance_usd, 4),
        "day_start_equity_usd": round(st.day_start_equity_usd, 4),
        "day_pnl_usd": round(day_pnl, 4),
        "peak_equity_usd": round(st.peak_equity_usd, 4),
        "account_dd_pct": round(dd_pct, 3),
        "day_new_entry_halted": st.day_new_entry_halted,
        "day_halt_reason": st.day_halt_reason,
        "emergency_paused": st.emergency_paused,
        "emergency_pause_reason": st.emergency_pause_reason,
        "cb_active": cb_active,
        "cb_reason": cb_reason,
        "cb_metrics": dict(cb_metrics),
        "warmed_up": ok_warm,
        "warmup_counts": warm_counts,
        "ws_age_ms": max(0, now_ms - st.ws_last_msg_ms) if st.ws_last_msg_ms > 0 else -1,
        "armed_entries_count": len(st.armed_entries),
        "armed_entries": [
            {
                "symbol": o.symbol,
                "limit_price": o.limit_price,
                "qty": o.qty,
                "ttl_left_sec": max(0, (o.expires_at_ms - now_ms) // 1000),
            }
            for o in sorted(st.armed_entries.values(), key=lambda x: x.symbol)
        ],
        "open_positions_count": len(st.open_positions),
        "open_notional_usd": round(open_notional, 2),
        "open_positions": open_pos_summary,
        "total_trades": st.total_trades,
        "win_trades": st.win_trades,
        "tp_hits": st.tp_hits,
        "sl_hits": st.sl_hits,
        "ttl_hits": st.ttl_hits,
        "cumulative_volume_usd": round(st.cumulative_volume_usd, 2),
        "cumulative_realized_pnl_usd": round(st.cumulative_realized_pnl_usd, 4),
    }


def _persist_all(
    state_dir: Path,
    engine: DeepWickEngine,
    spec: DeepWickSpec,
    now_ms: int,
    cb_active: bool,
    cb_reason: Optional[str],
    cb_metrics: Mapping[str, float],
) -> Dict[str, Any]:
    atomic_write_json(state_dir / "state.json", engine.state.to_dict(), mode=0o600)
    status = _build_status_payload(engine, spec, now_ms, cb_active, cb_reason, cb_metrics)
    atomic_write_json(state_dir / "status.json", status, mode=0o644)
    return status


class DeepWickRunner:
    """Orchestrates public WS feed, 2s live exchange reconciliation, and risk guards."""

    def __init__(
        self,
        *,
        profile: StrategyProfile,
        mode: ExecutionMode,
        state_dir: Path,
        public_client: BybitV5PublicClient,
        private_client: Optional[BybitV5PrivateClient] = None,
        envelope: Optional[LiveSmallEnvelope] = None,
        ws_url: str = BYBIT_PUBLIC_LINEAR_WS_URL,
        reconcile_interval_sec: float = 2.0,
    ) -> None:
        self.profile = profile
        self.spec = spec_for_profile(profile)
        self.mode = mode
        self.state_dir = state_dir
        self.ledger_path = state_dir / "ledger.jsonl"
        self.public_client = public_client
        self.private_client = private_client
        self.envelope = envelope
        self.ws_url = ws_url
        self.reconcile_interval_sec = reconcile_interval_sec

        if self.mode == ExecutionMode.LIVE_SMALL and (self.private_client is None or self.envelope is None):
            raise EnvelopeError("LIVE_SMALL mode requires private_client and signed envelope")

        self.state = _load_or_init_state(state_dir, profile, mode)
        self.instruments: Dict[str, InstrumentMeta] = {}
        self.engine: Optional[DeepWickEngine] = None
        self._order_lock = asyncio.Lock()
        self._in_flight: Set[str] = set()
        self._inflight_futures: Set[asyncio.Future[Any]] = set()
        self._stop_event = asyncio.Event()
        self._cb_active = True
        self._cb_reason: Optional[str] = "initializing"
        self._cb_metrics: Dict[str, float] = {}
        self._last_backfill_attempt_ms: int = 0
        self._backfill_task: Optional[asyncio.Task[Any]] = None
        self._reconcile_healthy: bool = False
        self._unsettled_short_symbols: Set[str] = set()
        self._shadow_last_mtm_eq: float = self.state.equity_usd

    def _is_reconcile_fresh(self, now_ms: int) -> bool:
        """Fail closed on new entries whenever account risk reconciliation failed or went stale."""
        if not self._reconcile_healthy:
            return False
        if self.state.last_reconcile_ms <= 0:
            return False
        return (now_ms - self.state.last_reconcile_ms) <= RECONCILE_STALE_MS

    def _eff_max_concurrent(self) -> int:
        if self.envelope is not None:
            return min(self.spec.max_concurrent, self.envelope.max_concurrent)
        return self.spec.max_concurrent

    def _eff_max_order_usd(self) -> float:
        if self.envelope is not None:
            return min(self.spec.max_order_usd_cap, self.envelope.max_order_usd)
        return self.spec.max_order_usd_cap

    def _eff_daily_halt_usd(self) -> float:
        if self.envelope is not None:
            return min(self.spec.daily_new_entry_halt_usd, self.envelope.daily_new_entry_halt_usd)
        return self.spec.daily_new_entry_halt_usd

    def _eff_max_slippage_bps(self) -> float:
        if self.envelope is not None:
            return min(self.spec.max_slippage_bps, self.envelope.max_slippage_bps)
        return self.spec.max_slippage_bps

    def _envelope_expiry_state(self, now_ms: int) -> Tuple[bool, bool]:
        """Return (block_entries, force_flatten) relative to envelope expiration."""
        if self.envelope is None:
            return False, False
        exp_ms = int(parse_iso_utc(self.envelope.expires_at_utc).timestamp() * 1000)
        rem_sec = (exp_ms - now_ms) / 1000.0
        block_entries = rem_sec <= PRE_EXPIRY_ENTRY_STOP_SECONDS
        force_flatten = rem_sec <= PRE_EXPIRY_FLATTEN_SECONDS
        return block_entries, force_flatten

    async def _run_tracked_thread(self, func, *args, **kwargs):
        loop = asyncio.get_running_loop()
        fut = loop.run_in_executor(None, lambda: func(*args, **kwargs))
        self._inflight_futures.add(fut)
        fut.add_done_callback(self._inflight_futures.discard)
        return await asyncio.shield(fut)

    def warmup_sync(self) -> Dict[str, Any]:
        # In LIVE_SMALL mode, authenticate account & cancel any crash-leftover entry orders FIRST
        # (before public REST instrument/ticker/kline warmup) so a public REST outage during restart
        # never leaves stale unmanaged entry orders resting on Bybit!
        acct_id = ""
        eq = 0.0
        avail = 0.0
        cancelled_stale_entries = 0
        if self.mode == ExecutionMode.LIVE_SMALL:
            assert self.private_client is not None
            # Verify HMAC, account_id, One-Way Mode, and expiry while allowing startup cleanup and
            # position protection even if NAV drifted below min_nav_usd or above max_nav_usd;
            # strict NAV entry bounds remain enforced on every new entry path and preflight!
            acct_id, eq, avail = self.private_client.verify_account_and_envelope(allow_nav_above_cap=True)
            cancelled_stale_entries = self.private_client.cancel_all_open_orders(entry_only=True)
            self.state.armed_entries.clear()
            atomic_write_json(self.state_dir / "state.json", self.state.to_dict(), mode=0o600)

        all_syms = (self.spec.market_ref_symbol,) + self.spec.universe
        self.instruments = self.public_client.fetch_instruments_info(all_syms)
        if self.spec.market_ref_symbol not in self.instruments:
            raise EnvelopeError(f"market reference symbol {self.spec.market_ref_symbol} missing on Bybit")

        eligible_alts = 0
        tickers = self.public_client.fetch_tickers(all_syms)
        for s in self.spec.universe:
            inst = self.instruments.get(s)
            tk = tickers.get(s)
            if inst is None or tk is None:
                continue
            mid = 0.5 * (tk[0] + tk[1])
            min_usd = max(inst.min_order_qty * mid, inst.min_notional_usd)
            if min_usd <= self.spec.clip_usd:
                eligible_alts += 1
        if eligible_alts < self.spec.min_ready_universe_symbols:
            raise EnvelopeError(
                f"eligible universe {eligible_alts} < min {self.spec.min_ready_universe_symbols}"
            )

        self.engine = DeepWickEngine(self.spec, self.state, self.instruments)
        now_ms = _now_ms()
        for sym, (bid1, ask1, last_px) in tickers.items():
            self.engine.update_ticker(sym, bid1, ask1, last_px, now_ms)
        for sym in all_syms:
            bars = self.public_client.fetch_closed_1m_klines(sym, now_ms, limit=90)
            for bar in bars:
                self.engine.append_closed_bar(sym, bar)

        cb_active, cb_reason, cb_metrics = self.engine.evaluate_systemic_cb(now_ms)
        self._cb_active, self._cb_reason, self._cb_metrics = cb_active, cb_reason, cb_metrics

        if self.mode == ExecutionMode.LIVE_SMALL:
            self.engine.check_day_rollover_and_equity_halts(
                eq, avail, now_ms, daily_halt_usd_cap=self._eff_daily_halt_usd()
            )
            append_jsonl(
                self.ledger_path,
                {
                    "event": "startup_warmup_ok",
                    "timestamp_utc": utc_iso_str(now_ms),
                    "account_id": acct_id,
                    "equity_usd": round(eq, 4),
                    "cancelled_stale_entries": cancelled_stale_entries,
                    "eligible_alts": eligible_alts,
                    "cb_active": cb_active,
                    "cb_reason": cb_reason,
                },
            )
        else:
            if self.state.shadow_cash_balance_usd <= 0.0:
                self.state.shadow_cash_balance_usd = (
                    self.state.equity_usd if self.state.equity_usd > 0.0 else 100.0
                )
            mtm_eq = self._compute_shadow_mtm_equity()
            self.engine.check_day_rollover_and_equity_halts(
                mtm_eq,
                self.state.shadow_cash_balance_usd,
                now_ms,
                daily_halt_usd_cap=self._eff_daily_halt_usd(),
            )
            self._shadow_last_mtm_eq = self.state.equity_usd
        self.state.last_reconcile_ms = now_ms
        self._reconcile_healthy = True
        return _persist_all(
            self.state_dir, self.engine, self.spec, now_ms, cb_active, cb_reason, cb_metrics
        )

    def backfill_klines_sync(
        self,
        symbols: Optional[Sequence[str]] = None,
        now_ms: Optional[int] = None,
    ) -> int:
        """Backfill closed 1m klines from public REST so systemic CB has a gap-free window."""
        assert self.engine is not None
        ts_now = _now_ms() if now_ms is None else now_ms
        targets = list(symbols) if symbols is not None else self.engine.symbols_needing_backfill(ts_now)
        if not targets:
            return 0
        total_added = 0
        for sym in targets:
            bars = self.public_client.fetch_closed_1m_klines(sym, ts_now, limit=90)
            total_added += self.engine.merge_backfilled_bars(sym, bars)
        cb_active, cb_reason, cb_metrics = self.engine.evaluate_systemic_cb(ts_now)
        self._cb_active, self._cb_reason, self._cb_metrics = cb_active, cb_reason, cb_metrics
        append_jsonl(
            self.ledger_path,
            {
                "event": "kline_backfill_completed",
                "timestamp_utc": utc_iso_str(ts_now),
                "symbols_count": len(targets),
                "bars_added": total_added,
                "cb_active": cb_active,
                "cb_reason": cb_reason,
            },
        )
        return total_added

    async def _run_backfill_once(self, symbols: Optional[Sequence[str]] = None) -> None:
        try:
            await asyncio.to_thread(self.backfill_klines_sync, symbols)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            append_jsonl(
                self.ledger_path,
                {
                    "event": "kline_backfill_error",
                    "timestamp_utc": utc_iso_str(_now_ms()),
                    "error": str(exc)[:200],
                },
            )

    def _schedule_backfill_task(self, symbols: Optional[Sequence[str]] = None) -> None:
        """Schedule non-blocking background kline backfill outside _order_lock (never delays emergency exits)."""
        if self._stop_event.is_set() or self.state.emergency_paused:
            return
        if self._backfill_task is not None and not self._backfill_task.done():
            return
        self._backfill_task = asyncio.create_task(
            self._run_backfill_once(symbols),
            name="deep_wick_kline_backfill",
        )

    def _ensure_open_position_tracked(
        self,
        sym: str,
        signed_qty: float,
        avg_entry: float,
        mark_px: float,
        now_ms: int,
    ) -> Optional[OpenPosition]:
        """Atomically record a live long position in state BEFORE releasing armed_entries occupancy."""
        assert self.engine is not None
        if signed_qty <= 0.0:
            return None
        existing = self.state.open_positions.get(sym)
        if existing is not None:
            return existing
        entry_px = avg_entry if avg_entry > 0.0 else mark_px
        if not (math.isfinite(entry_px) and entry_px > 0.0):
            return None
        pos = self.engine.build_open_position(sym, signed_qty, entry_px, now_ms)
        self.state.open_positions[sym] = pos
        append_jsonl(
            self.ledger_path,
            {
                "event": "position_opened",
                "timestamp_utc": utc_iso_str(now_ms),
                "symbol": sym,
                "qty": pos.qty,
                "entry_price": pos.entry_price,
                "tp_price": pos.tp_price,
                "sl_price": round(pos.sl_price, 6),
                "deadline_utc": utc_iso_str(pos.deadline_ms),
            },
        )
        return pos

    def _account_exit_order_fill(
        self,
        pos: OpenPosition,
        order_id: str,
        exec_qty: float,
        avg_px: float,
        *,
        is_taker: bool,
        qty_step: float,
    ) -> float:
        return _account_exit_order_fill_on_pos(
            pos, order_id, exec_qty, avg_px, is_taker=is_taker, qty_step=qty_step
        )

    def _poll_pending_ioc_exit_fills(self, pos: OpenPosition, sym: str, qty_step: float) -> float:
        assert self.private_client is not None
        applied_total = 0.0
        for oid in list(pos.exit_order_accounted_qty.keys()):
            if (pos.qty + pos.unattributed_closed_qty) <= 0.0:
                break
            _st_str, exec_q, avg_px = self.private_client.fetch_order_status(sym, oid)
            applied_total += self._account_exit_order_fill(
                pos, oid, exec_q, avg_px, is_taker=True, qty_step=qty_step
            )
        return applied_total

    def _reconcile_closed_positions(
        self,
        ex_positions: Mapping[str, Tuple[float, float, float]],
        ex_tp_by_sym: Mapping[str, List[dict]],
        now_ms: int,
    ) -> bool:
        """Reconcile confirmed-closed positions per symbol; return False if any symbol errored."""
        assert self.engine is not None and self.private_client is not None
        all_ok = True
        for sym in list(self.state.open_positions.keys()):
            if sym not in ex_positions or abs(ex_positions[sym][0]) <= 0.0:
                try:
                    # Keep position in state.open_positions until ALL network queries & cancellations succeed
                    # so transient errors cleanly retry on the next reconciliation tick without losing stats
                    # AND without blocking risk-reducing exits on other symbols!
                    pos = self.state.open_positions[sym]
                    inst = self.instruments.get(sym)
                    qty_step = inst.qty_step if inst is not None else 1e-8
                    for leftover in ex_tp_by_sym.get(sym, []):
                        self.private_client.cancel_order(sym, str(leftover["orderId"]))
                    close_reason = pos.pending_exit_reason or "external_or_tp"
                    is_taker_exit = pos.pending_exit_reason is not None

                    # First fold in any tracked IOC exit chunk fills that have not yet been accounted (idempotent).
                    if (pos.qty + pos.unattributed_closed_qty) > 0.0 and pos.exit_order_accounted_qty:
                        self._poll_pending_ioc_exit_fills(pos, sym, qty_step)

                    # Fetch final order status BEFORE mutating residual qty or removing open_positions[sym].
                    fallback_exit_px = pos.tp_price
                    tp_filled = False
                    residual_qty = pos.qty + pos.unattributed_closed_qty
                    if residual_qty > 0.0:
                        if pos.last_exit_order_id and is_taker_exit:
                            _st_str, exec_q, avg_px = self.private_client.fetch_order_status(
                                sym, pos.last_exit_order_id
                            )
                            if exec_q > 0.0 and avg_px > 0.0:
                                fallback_exit_px = avg_px
                            else:
                                tq = self.engine.tickers.get(sym)
                                if tq is not None and tq.last_px > 0:
                                    fallback_exit_px = tq.last_px
                        elif pos.tp_order_id and not is_taker_exit:
                            _st_str, exec_q, avg_px = self.private_client.fetch_order_status(
                                sym, pos.tp_order_id
                            )
                            if exec_q > 0.0 and avg_px > 0.0:
                                close_reason = "tp_passive_filled"
                                fallback_exit_px = avg_px
                                tp_filled = True
                            else:
                                tq = self.engine.tickers.get(sym)
                                if tq is not None and tq.last_px > 0:
                                    fallback_exit_px = tq.last_px
                        else:
                            tq = self.engine.tickers.get(sym)
                            if tq is not None and tq.last_px > 0:
                                fallback_exit_px = tq.last_px
                        exit_fee_rate = 0.00055 if is_taker_exit else 0.0002
                        final_entry_cost = residual_qty * pos.entry_price
                        final_exit_notional = residual_qty * fallback_exit_px
                        final_fee = final_entry_cost * 0.0002 + final_exit_notional * exit_fee_rate
                        pos.cum_closed_qty += residual_qty
                        pos.cum_entry_cost_closed_usd += final_entry_cost
                        pos.cum_exit_notional_usd += final_exit_notional
                        pos.cum_exit_fee_usd += final_fee
                        pos.qty = 0.0
                        pos.unattributed_closed_qty = 0.0

                    if pos.pending_exit_reason == "catastrophic_sl":
                        self.state.sl_hits += 1
                    elif pos.pending_exit_reason == "ttl_60m":
                        self.state.ttl_hits += 1
                    elif tp_filled:
                        self.state.tp_hits += 1

                    total_closed_qty = pos.cum_closed_qty
                    total_entry_cost = pos.cum_entry_cost_closed_usd
                    total_exit_notional = pos.cum_exit_notional_usd
                    total_fee = pos.cum_exit_fee_usd
                    eff_exit_px = (
                        total_exit_notional / total_closed_qty if total_closed_qty > 0.0 else fallback_exit_px
                    )
                    est_net = (total_exit_notional - total_entry_cost) - total_fee
                    total_vol = total_entry_cost + total_exit_notional
                    self.state.total_trades += 1
                    if est_net > 0.0:
                        self.state.win_trades += 1
                    self.state.cumulative_volume_usd += total_vol
                    self.state.cumulative_realized_pnl_usd += est_net
                    self.state.symbol_cooldown_until_ms[sym] = (
                        now_ms + self.spec.symbol_cooldown_seconds * 1000
                    )
                    # All queries & stats updates succeeded: now remove from open_positions!
                    self.state.open_positions.pop(sym, None)
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "position_closed",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "reason": close_reason,
                            "qty": total_closed_qty,
                            "entry_price": pos.entry_price,
                            "exit_price": round(eff_exit_px, 8),
                            "volume_usd": round(total_vol, 4),
                            "est_net_usd": round(est_net, 4),
                            "hold_sec": max(0, (now_ms - pos.opened_at_ms) // 1000),
                        },
                    )
                except Exception as sym_exc:
                    all_ok = False
                    self._reconcile_healthy = False
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "symbol_reconcile_error",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "phase": "closed_position",
                            "error": str(sym_exc)[:200],
                        },
                    )
        return all_ok

    def _resolve_exit_meta(
        self, sym: str, now_ms: int
    ) -> Tuple[Optional[InstrumentMeta], float, float]:
        """Resolve live instrument & fresh BBO for exits, refreshing via public REST when stale or absent."""
        inst = self.instruments.get(sym)
        if inst is None:
            fetched_insts = self.public_client.fetch_instruments_info([sym])
            inst = fetched_insts.get(sym)
            if inst is not None:
                self.instruments[sym] = inst
        tq = self.engine.tickers.get(sym) if self.engine is not None else None
        if tq is not None and tq.is_valid() and (now_ms - tq.updated_ms) <= self.spec.ticker_stale_ms:
            return inst, tq.bid1, tq.ask1
        fetched_tks = self.public_client.fetch_tickers([sym])
        tk = fetched_tks.get(sym)
        if tk is not None:
            if self.engine is not None:
                self.engine.update_ticker(sym, tk[0], tk[1], tk[2], now_ms, from_ws=False)
            return inst, tk[0], tk[1]
        if tq is not None and tq.is_valid():
            return inst, tq.bid1, tq.ask1
        return inst, 0.0, 0.0

    def _submit_chunked_ioc_exit(
        self,
        *,
        sym: str,
        side: str,
        qty: float,
        bid1: float,
        ask1: float,
        inst: InstrumentMeta,
        link_tag: str,
        nav_usd: float,
        now_ms: int,
        on_chunk: Optional[Callable[[str, str, float, float], None]] = None,
    ) -> List[Tuple[str, str, float, float]]:
        """Slice reduce-only IOC exit so every order strictly obeys envelope.max_order_usd.

        Invokes ``on_chunk`` immediately after each chunk succeeds (before submitting the next chunk)
        so earlier fills are accounted and persisted even if a subsequent chunk raises an error.
        """
        assert self.private_client is not None
        slip = self._eff_max_slippage_bps() * 1e-4
        cap_ref_px = max(bid1, ask1) * (1.0 + slip) + inst.tick_size
        chunks = slice_qty_for_order_cap(qty, cap_ref_px, inst, self._eff_max_order_usd())
        results: List[Tuple[str, str, float, float]] = []
        for idx, ch_qty in enumerate(chunks):
            oid, st_str, ex_q, ex_px = self.private_client.place_ioc_reduce_only(
                symbol=sym,
                side=side,
                qty=ch_qty,
                bid1=bid1,
                ask1=ask1,
                inst=inst,
                order_link_id=_unique_link_id(EXIT_LINK_PREFIX, f"{link_tag[:3]}{idx}{sym[:5]}"),
                nav_usd=nav_usd,
            )
            results.append((oid, st_str, ex_q, ex_px))
            if on_chunk is not None:
                on_chunk(oid, st_str, ex_q, ex_px)
        return results

    def _reconcile_live_sync(self, now_ms: int) -> None:
        assert self.engine is not None and self.private_client is not None
        wallet_ok = True
        try:
            eq, avail = self.private_client.fetch_wallet_equity()
            day_halted, emerg_paused = self.engine.check_day_rollover_and_equity_halts(
                eq, avail, now_ms, daily_halt_usd_cap=self._eff_daily_halt_usd()
            )
        except Exception as wallet_exc:
            # Isolate risk-reducing exits from wallet-balance failures: keep new entries closed
            # and cancel resting entries, while still executing SL, TTL, pre-expiry, and TP protection!
            wallet_ok = False
            self._reconcile_healthy = False
            eq = (
                self.state.equity_usd
                if self.state.equity_usd > 0.0
                else (self.envelope.max_nav_usd if self.envelope is not None else 100.0)
            )
            day_halted = True
            emerg_paused = self.state.emergency_paused
            append_jsonl(
                self.ledger_path,
                {
                    "event": "wallet_equity_query_error",
                    "timestamp_utc": utc_iso_str(now_ms),
                    "error": str(wallet_exc)[:200],
                },
            )
        # Never run blocking REST kline backfill inside risk reconciliation; evaluate CB from memory
        # (fail-closed on any gap/staleness) while background backfill repairs missing bars off-lock.
        cb_active, cb_reason, cb_metrics = self.engine.evaluate_systemic_cb(now_ms)
        self._cb_active, self._cb_reason, self._cb_metrics = cb_active, cb_reason, cb_metrics
        env_block_entries, env_force_flatten = self._envelope_expiry_state(now_ms)
        if env_force_flatten and not self.state.emergency_paused:
            self.state.emergency_paused = True
            self.state.emergency_pause_reason = "envelope_pre_expiry_winddown"
            self.state.day_new_entry_halted = True
            self.state.day_halt_reason = "envelope_pre_expiry_winddown"
            emerg_paused = True

        ex_positions = self.private_client.fetch_open_positions()
        ex_orders = self.private_client.fetch_open_orders()

        reconcile_clean = wallet_ok
        # 1. Emergency account kill-switch / pre-expiry winddown: cancel ALL orders, adopt any newly filled
        #    long positions, chunk-flatten ALL positions (isolating per-symbol errors), and reconcile closed stats!
        if emerg_paused:
            cancelled = self.private_client.cancel_all_open_orders(entry_only=False)
            self.state.armed_entries.clear()
            # Re-read positions after cancel in case an entry filled during cancel, and adopt any new long!
            ex_positions = self.private_client.fetch_open_positions()
            for sym, (signed_qty, avg_px, mark_px) in ex_positions.items():
                if signed_qty > 0.0 and sym not in self.state.open_positions:
                    self._ensure_open_position_tracked(sym, signed_qty, avg_px, mark_px, now_ms)
            submitted_any = False
            for sym, (signed_qty, _avg_px, _mark_px) in ex_positions.items():
                try:
                    inst, bid1, ask1 = self._resolve_exit_meta(sym, now_ms)
                    if inst is None or bid1 <= 0.0 or ask1 <= 0.0:
                        continue
                    side = "Sell" if signed_qty > 0 else "Buy"
                    tracked_pos = self.state.open_positions.get(sym) if signed_qty > 0 else None
                    if tracked_pos is not None:
                        tracked_pos.pending_exit_reason = (
                            tracked_pos.pending_exit_reason
                            or self.state.emergency_pause_reason
                            or "emergency_flatten"
                        )
                        if tracked_pos.tp_order_id:
                            _st_tp, tp_exec_q, tp_avg_px = self.private_client.fetch_order_status(
                                sym, tracked_pos.tp_order_id
                            )
                            if tp_exec_q > 0.0 and tp_avg_px > 0.0:
                                _account_exit_order_fill_on_pos(
                                    tracked_pos,
                                    tracked_pos.tp_order_id,
                                    tp_exec_q,
                                    tp_avg_px,
                                    is_taker=False,
                                    qty_step=inst.qty_step,
                                )
                            tracked_pos.tp_order_id = None

                    def _on_emg_chunk(
                        oid: str,
                        st_str: str,
                        ex_q: float,
                        ex_px: float,
                        _sym: str = sym,
                        _side: str = side,
                        _pos: Optional[OpenPosition] = tracked_pos,
                        _step: float = inst.qty_step,
                    ) -> None:
                        nonlocal submitted_any
                        submitted_any = True
                        if _pos is not None:
                            _pos.last_exit_order_id = oid
                            self._account_exit_order_fill(
                                _pos, oid, ex_q, ex_px, is_taker=True, qty_step=_step
                            )
                            atomic_write_json(self.state_dir / "state.json", self.state.to_dict(), mode=0o600)
                        append_jsonl(
                            self.ledger_path,
                            {
                                "event": "emergency_flatten_order",
                                "timestamp_utc": utc_iso_str(now_ms),
                                "symbol": _sym,
                                "side": _side,
                                "order_id": oid,
                                "status": st_str,
                                "exec_qty": ex_q,
                                "avg_price": ex_px,
                                "reason": self.state.emergency_pause_reason,
                                "cancelled_open_orders": cancelled,
                            },
                        )

                    self._submit_chunked_ioc_exit(
                        sym=sym,
                        side=side,
                        qty=abs(signed_qty),
                        bid1=bid1,
                        ask1=ask1,
                        inst=inst,
                        link_tag="emg",
                        nav_usd=eq,
                        now_ms=now_ms,
                        on_chunk=_on_emg_chunk,
                    )
                except Exception as sym_exc:
                    reconcile_clean = False
                    self._reconcile_healthy = False
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "symbol_reconcile_error",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "phase": "emergency_flatten",
                            "error": str(sym_exc)[:200],
                        },
                    )
            if submitted_any:
                ex_positions = self.private_client.fetch_open_positions()
            if not self._reconcile_closed_positions(ex_positions, {}, now_ms):
                reconcile_clean = False
            for sym, (signed_qty, _avg_px, mark_px) in ex_positions.items():
                tracked_pos = self.state.open_positions.get(sym)
                inst = self.instruments.get(sym)
                if tracked_pos is not None and inst is not None and signed_qty > 0.0:
                    if signed_qty < tracked_pos.qty - inst.qty_step * 0.5:
                        try:
                            self._poll_pending_ioc_exit_fills(tracked_pos, sym, inst.qty_step)
                        except Exception as sym_exc:
                            reconcile_clean = False
                            self._reconcile_healthy = False
                            append_jsonl(
                                self.ledger_path,
                                {
                                    "event": "symbol_reconcile_error",
                                    "timestamp_utc": utc_iso_str(now_ms),
                                    "symbol": sym,
                                    "phase": "emergency_poll_exit",
                                    "error": str(sym_exc)[:200],
                                },
                            )
                        if signed_qty < tracked_pos.qty - inst.qty_step * 0.5:
                            tracked_pos.unattributed_closed_qty += tracked_pos.qty - signed_qty
                            tracked_pos.qty = signed_qty
            if reconcile_clean:
                self.state.last_reconcile_ms = now_ms
                self._reconcile_healthy = True
            _persist_all(self.state_dir, self.engine, self.spec, now_ms, cb_active, cb_reason, cb_metrics)
            return

        # 2. If daily -$5 halt, systemic CB, stale WS, pre-expiry window, or NAV outside entry bounds:
        #    cancel ALL resting entry orders while preserving protective reduceOnly TP orders.
        ws_stale = self.state.ws_last_msg_ms <= 0 or (now_ms - self.state.ws_last_msg_ms) > self.spec.ws_stale_ms
        nav_out_of_bounds = (
            eq < self.spec.min_nav_usd
            or (self.envelope is not None and eq > self.envelope.max_nav_usd)
        )
        if day_halted or cb_active or ws_stale or env_block_entries or nav_out_of_bounds:
            if self.state.armed_entries or any(
                (not bool(o.get("reduceOnly"))) or str(o.get("orderLinkId") or "").startswith(ENTRY_LINK_PREFIX)
                for o in ex_orders
            ):
                cancelled = self.private_client.cancel_all_open_orders(entry_only=True)
                # Refresh positions AFTER cancel so any entry filled during cancel preserves slot occupancy!
                ex_positions = self.private_client.fetch_open_positions()
                ex_orders = self.private_client.fetch_open_orders()
                ex_by_link_guard = {
                    str(o.get("orderLinkId") or ""): o for o in ex_orders if o.get("orderLinkId")
                }
                for sym in list(self.state.armed_entries.keys()):
                    try:
                        armed = self.state.armed_entries[sym]
                        if not armed.order_id and armed.order_link_id in ex_by_link_guard:
                            armed.order_id = str(ex_by_link_guard[armed.order_link_id].get("orderId") or "")
                        if sym in ex_positions and abs(ex_positions[sym][0]) > 0.0:
                            if ex_positions[sym][0] > 0.0:
                                self._ensure_open_position_tracked(sym, *ex_positions[sym], now_ms)
                            self.state.armed_entries.pop(sym, None)
                            continue
                        if armed.order_id:
                            st_str, exec_q, _ = self.private_client.fetch_order_status(sym, armed.order_id)
                            if exec_q <= 0.0 and st_str in ("Cancelled", "Rejected", "Deactivated"):
                                self.state.armed_entries.pop(sym, None)
                        elif armed.order_link_id:
                            lookup = getattr(self.private_client, "fetch_order_status_by_link_id", None)
                            if callable(lookup):
                                found_oid, st_str, exec_q, _ = lookup(sym, armed.order_link_id)
                                if found_oid:
                                    armed.order_id = found_oid
                                if exec_q <= 0.0 and st_str in ("Cancelled", "Rejected", "Deactivated", "NotFound"):
                                    self.state.armed_entries.pop(sym, None)
                    except Exception as sym_exc:
                        reconcile_clean = False
                        self._reconcile_healthy = False
                        append_jsonl(
                            self.ledger_path,
                            {
                                "event": "symbol_reconcile_error",
                                "timestamp_utc": utc_iso_str(now_ms),
                                "symbol": sym,
                                "phase": "guard_entry",
                                "error": str(sym_exc)[:200],
                            },
                        )
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "entries_cancelled_guard",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "cancelled_count": cancelled,
                        "day_halted": day_halted,
                        "cb_active": cb_active,
                        "cb_reason": cb_reason,
                        "ws_stale": ws_stale,
                        "env_block_entries": env_block_entries,
                    },
                )

        ex_order_by_id = {str(o.get("orderId") or ""): o for o in ex_orders}
        ex_order_by_link = {
            str(o.get("orderLinkId") or ""): o for o in ex_orders if o.get("orderLinkId")
        }

        # 3. Reconcile tracked armed entry orders (confirm terminal fill/cancel BEFORE releasing concurrency slot!).
        need_pos_refresh = False
        for sym in list(self.state.armed_entries.keys()):
            try:
                armed = self.state.armed_entries[sym]
                # Resolve any create-response-unknown pending placeholder via orderLinkId first.
                if not armed.order_id and armed.order_link_id in ex_order_by_link:
                    armed.order_id = str(ex_order_by_link[armed.order_link_id].get("orderId") or "")
                in_ex_pos = sym in ex_positions and abs(ex_positions[sym][0]) > 0.0
                expired = now_ms >= armed.expires_at_ms
                still_open = bool(armed.order_id) and armed.order_id in ex_order_by_id
                if in_ex_pos:
                    if ex_positions[sym][0] > 0.0:
                        self._ensure_open_position_tracked(sym, *ex_positions[sym], now_ms)
                    if still_open:
                        self.private_client.cancel_order(sym, armed.order_id)
                        ex_order_by_id.pop(armed.order_id, None)
                        need_pos_refresh = True
                    self.state.armed_entries.pop(sym, None)
                elif expired or not still_open:
                    if still_open:
                        self.private_client.cancel_order(sym, armed.order_id)
                        ex_order_by_id.pop(armed.order_id, None)
                    if armed.order_id:
                        st_str, exec_q, _ = self.private_client.fetch_order_status(sym, armed.order_id)
                    else:
                        lookup = getattr(self.private_client, "fetch_order_status_by_link_id", None)
                        if callable(lookup):
                            found_oid, st_str, exec_q, _ = lookup(sym, armed.order_link_id)
                            if found_oid:
                                armed.order_id = found_oid
                                if expired and st_str in ("New", "Untriggered"):
                                    self.private_client.cancel_order(sym, found_oid)
                                    st_str, exec_q, _ = self.private_client.fetch_order_status(sym, found_oid)
                        else:
                            st_str, exec_q = "Unknown", 0.0
                    if exec_q > 0.0 or st_str in ("Filled", "PartiallyFilled"):
                        need_pos_refresh = True
                        # Keep slot reserved until refreshed ex_positions confirms position takeover below.
                    elif st_str in ("Cancelled", "Rejected", "Deactivated", "NotFound"):
                        self.state.armed_entries.pop(sym, None)
                        if expired:
                            append_jsonl(
                                self.ledger_path,
                                {
                                    "event": "entry_quote_expired",
                                    "timestamp_utc": utc_iso_str(now_ms),
                                    "symbol": sym,
                                    "order_id": armed.order_id,
                                    "limit_price": armed.limit_price,
                                },
                            )
                    else:
                        # Unknown or still-open status: retain concurrency slot conservatively until confirmed.
                        need_pos_refresh = True
            except Exception as sym_exc:
                reconcile_clean = False
                self._reconcile_healthy = False
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "symbol_reconcile_error",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "symbol": sym,
                        "phase": "armed_entry",
                        "error": str(sym_exc)[:200],
                    },
                )

        if need_pos_refresh:
            try:
                ex_positions = self.private_client.fetch_open_positions()
            except Exception as ref_exc:
                reconcile_clean = False
                self._reconcile_healthy = False
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "symbol_reconcile_error",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "symbol": "*",
                        "phase": "refresh_positions",
                        "error": str(ref_exc)[:200],
                    },
                )
            for sym in list(self.state.armed_entries.keys()):
                if sym in ex_positions and abs(ex_positions[sym][0]) > 0.0:
                    if ex_positions[sym][0] > 0.0:
                        self._ensure_open_position_tracked(sym, *ex_positions[sym], now_ms)
                    self.state.armed_entries.pop(sym, None)

        # Ensure EVERY live exchange long position is recorded in state.open_positions BEFORE any
        # potentially failing public REST metadata/ticker refresh so concurrency occupancy never drops!
        for sym, (signed_qty, avg_entry, mark_px) in ex_positions.items():
            if signed_qty > 0.0 and sym not in self.state.open_positions:
                self._ensure_open_position_tracked(sym, signed_qty, avg_entry, mark_px, now_ms)

        # Cancel any orphaned dw-ent- order not tracked in state.armed_entries.
        tracked_entry_ids = {o.order_id for o in self.state.armed_entries.values() if o.order_id}
        tracked_entry_links = {o.order_link_id for o in self.state.armed_entries.values() if o.order_link_id}
        for oid, o in list(ex_order_by_id.items()):
            link_id = str(o.get("orderLinkId") or "")
            if (
                link_id.startswith(ENTRY_LINK_PREFIX)
                and oid not in tracked_entry_ids
                and link_id not in tracked_entry_links
            ):
                try:
                    self.private_client.cancel_order(str(o["symbol"]), oid)
                    ex_order_by_id.pop(oid, None)
                except Exception as sym_exc:
                    reconcile_clean = False
                    self._reconcile_healthy = False
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "symbol_reconcile_error",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": str(o.get("symbol") or ""),
                            "phase": "orphan_entry",
                            "error": str(sym_exc)[:200],
                        },
                    )

        # Map resting reduce-only Sell orders by symbol.
        ex_tp_by_sym: Dict[str, List[dict]] = {}
        for o in ex_order_by_id.values():
            if bool(o.get("reduceOnly")) and str(o.get("side") or "") == "Sell":
                ex_tp_by_sym.setdefault(str(o["symbol"]), []).append(o)

        # 4. Detect closed positions first (per-symbol isolated so a status error never blocks Step 5 exits!).
        if not self._reconcile_closed_positions(ex_positions, ex_tp_by_sym, now_ms):
            reconcile_clean = False

        # 5. Reconcile open positions on exchange (protect every long, flatten unexpected shorts).
        # Track ANY unexpected short position immediately so new entries stay blocked until confirmed flat!
        # Isolate per-symbol metadata/order failures so one stale/failing symbol NEVER blocks exits on others!
        short_syms = {s for s, (sq, _, _) in ex_positions.items() if sq < 0.0}
        self._unsettled_short_symbols = set(short_syms)
        short_flatten_attempted = False
        for sym, (signed_qty, avg_entry, mark_px) in ex_positions.items():
            try:
                inst, bid1, ask1 = self._resolve_exit_meta(sym, now_ms)
                if inst is None:
                    continue
                if signed_qty < 0.0:
                    if bid1 > 0.0 and ask1 > 0.0:
                        short_flatten_attempted = True
                        self._submit_chunked_ioc_exit(
                            sym=sym,
                            side="Buy",
                            qty=abs(signed_qty),
                            bid1=bid1,
                            ask1=ask1,
                            inst=inst,
                            link_tag="sht",
                            nav_usd=eq,
                            now_ms=now_ms,
                        )
                    continue

                entry_px = avg_entry if avg_entry > 0.0 else mark_px
                pos = self.state.open_positions.get(sym)
                if pos is None:
                    pos = self._ensure_open_position_tracked(sym, signed_qty, avg_entry, mark_px, now_ms)
                    if pos is None:
                        continue
                else:
                    if pos.exit_order_accounted_qty and (pos.qty + pos.unattributed_closed_qty) > 0.0:
                        self._poll_pending_ioc_exit_fills(pos, sym, inst.qty_step)
                    if abs(signed_qty - pos.qty) > inst.qty_step * 0.5:
                        # When IOC orders are pending and order-status lags ex_positions, defer unconfirmed
                        # shrinkage into unattributed_closed_qty so subsequent order-status catch-up never
                        # double-deducts pos.qty and never strands real remaining exchange quantity!
                        if signed_qty < pos.qty:
                            delta_closed = pos.qty - signed_qty
                            if pos.pending_exit_reason is not None or pos.exit_order_accounted_qty:
                                pos.unattributed_closed_qty += delta_closed
                                pos.qty = signed_qty
                            else:
                                tp_attributed = False
                                if pos.tp_order_id:
                                    _st_s, eq_part, avg_part = self.private_client.fetch_order_status(
                                        sym, pos.tp_order_id
                                    )
                                    if eq_part > 0.0 and avg_part > 0.0:
                                        part_entry_cost = delta_closed * pos.entry_price
                                        part_exit_notional = delta_closed * avg_part
                                        part_fee = part_entry_cost * 0.0002 + part_exit_notional * 0.0002
                                        pos.cum_closed_qty += delta_closed
                                        pos.cum_entry_cost_closed_usd += part_entry_cost
                                        pos.cum_exit_notional_usd += part_exit_notional
                                        pos.cum_exit_fee_usd += part_fee
                                        tp_attributed = True
                                if not tp_attributed:
                                    pos.unattributed_closed_qty += delta_closed
                                pos.qty = signed_qty
                        else:
                            if not pos.exit_order_accounted_qty:
                                pos.qty = signed_qty
                        pos.entry_price = entry_px
                        pos.tp_price = quantize_up(entry_px * (1.0 + self.spec.tp_bps * 1e-4), inst.tick_size)
                        pos.sl_price = entry_px * (1.0 - self.spec.catastrophic_sl_bps * 1e-4)
                        for tp_o in ex_tp_by_sym.get(sym, []):
                            self.private_client.cancel_order(sym, str(tp_o["orderId"]))
                        ex_tp_by_sym[sym] = []
                        pos.tp_order_id = None
                if pos.qty <= 0.0:
                    continue

                # Check immediate SL or 60m TTL exit using refreshed BBO and live exchange mark_px!
                exit_reason = pos.pending_exit_reason or self.engine.evaluate_position_exit(
                    pos,
                    now_ms,
                    fresh_bid1=bid1 if bid1 > 0.0 else None,
                    mark_price=mark_px if mark_px > 0.0 else None,
                )
                if exit_reason is not None:
                    pos.pending_exit_reason = exit_reason
                    tp_ids_to_reconcile: List[str] = []
                    for tp_o in ex_tp_by_sym.get(sym, []):
                        tid = str(tp_o["orderId"])
                        self.private_client.cancel_order(sym, tid)
                        if tid not in tp_ids_to_reconcile:
                            tp_ids_to_reconcile.append(tid)
                    if pos.tp_order_id and pos.tp_order_id not in tp_ids_to_reconcile:
                        tp_ids_to_reconcile.append(pos.tp_order_id)
                    for tid in tp_ids_to_reconcile:
                        _st_tp, tp_exec_q, tp_avg_px = self.private_client.fetch_order_status(sym, tid)
                        if tp_exec_q > 0.0 and tp_avg_px > 0.0:
                            _account_exit_order_fill_on_pos(
                                pos, tid, tp_exec_q, tp_avg_px, is_taker=False, qty_step=inst.qty_step
                            )
                    pos.tp_order_id = None
                    if pos.qty <= 0.0:
                        continue
                    if bid1 > 0.0 and ask1 > 0.0:
                        def _on_exit_chunk(
                            oid: str,
                            st_str: str,
                            ex_q: float,
                            ex_px: float,
                            _sym: str = sym,
                            _pos: OpenPosition = pos,
                            _reason: str = exit_reason,
                            _step: float = inst.qty_step,
                        ) -> None:
                            _pos.last_exit_order_id = oid
                            self._account_exit_order_fill(
                                _pos, oid, ex_q, ex_px, is_taker=True, qty_step=_step
                            )
                            atomic_write_json(self.state_dir / "state.json", self.state.to_dict(), mode=0o600)
                            append_jsonl(
                                self.ledger_path,
                                {
                                    "event": "position_exit_submitted",
                                    "timestamp_utc": utc_iso_str(now_ms),
                                    "symbol": _sym,
                                    "reason": _reason,
                                    "order_id": oid,
                                    "status": st_str,
                                    "exec_qty": ex_q,
                                    "avg_price": ex_px,
                                },
                            )

                        self._submit_chunked_ioc_exit(
                            sym=sym,
                            side="Sell",
                            qty=pos.qty,
                            bid1=bid1,
                            ask1=ask1,
                            inst=inst,
                            link_tag=exit_reason[:3],
                            nav_usd=eq,
                            now_ms=now_ms,
                            on_chunk=_on_exit_chunk,
                        )
                    continue

                # Ensure a resting PostOnly reduceOnly TP Sell order exists strictly within envelope.max_order_usd.
                eff_tp_px = pos.tp_price
                if ask1 > 0.0:
                    eff_tp_px = max(pos.tp_price, quantize_up(ask1, inst.tick_size))
                max_tp_qty = quantize_down(self._eff_max_order_usd() / eff_tp_px, inst.qty_step)
                target_tp_qty = min(pos.qty, max_tp_qty) if max_tp_qty > 0.0 else pos.qty
                target_tp_qty = quantize_down(target_tp_qty, inst.qty_step)
                active_tps = ex_tp_by_sym.get(sym, [])
                has_matching_tp = any(
                    abs(float(o.get("leavesQty") or o.get("qty") or 0.0) - target_tp_qty) <= inst.qty_step * 0.5
                    for o in active_tps
                )
                if target_tp_qty > 0.0 and not has_matching_tp:
                    for stale_tp in active_tps:
                        self.private_client.cancel_order(sym, str(stale_tp["orderId"]))
                    oid, st_str = self.private_client.place_post_only_limit(
                        symbol=sym,
                        side="Sell",
                        qty=target_tp_qty,
                        price=eff_tp_px,
                        reduce_only=True,
                        order_link_id=_unique_link_id(TP_LINK_PREFIX, sym),
                        inst=inst,
                        nav_usd=eq,
                    )
                    if st_str not in ("Cancelled", "Rejected"):
                        pos.tp_order_id = oid
                        pos.tp_order_price = eff_tp_px
                        pos.tp_order_qty = target_tp_qty
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "tp_order_submitted",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "order_id": oid,
                            "status": st_str,
                            "qty": target_tp_qty,
                            "price": eff_tp_px,
                        },
                    )
            except Exception as sym_exc:
                reconcile_clean = False
                self._reconcile_healthy = False
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "symbol_reconcile_error",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "symbol": sym,
                        "phase": "open_position",
                        "error": str(sym_exc)[:200],
                    },
                )

        if short_flatten_attempted:
            post_short_positions = self.private_client.fetch_open_positions()
            self._unsettled_short_symbols = {
                s for s, (sq, _, _) in post_short_positions.items() if sq < 0.0
            }

        if reconcile_clean:
            self.state.last_reconcile_ms = now_ms
            self._reconcile_healthy = True
        _persist_all(self.state_dir, self.engine, self.spec, now_ms, cb_active, cb_reason, cb_metrics)

    def _compute_shadow_mtm_equity(self) -> float:
        """Compute Shadow mark-to-market equity = realized cash balance + open unrealized PnL."""
        assert self.engine is not None
        if self.state.shadow_cash_balance_usd <= 0.0:
            self.state.shadow_cash_balance_usd = (
                self.state.equity_usd if self.state.equity_usd > 0.0 else 100.0
            )
        elif (
            self._shadow_last_mtm_eq > 0.0
            and abs(self.state.equity_usd - self._shadow_last_mtm_eq) > 1e-6
        ):
            self.state.shadow_cash_balance_usd = self.state.equity_usd
        unrealized = 0.0
        for sym, pos in self.state.open_positions.items():
            tq = self.engine.tickers.get(sym)
            if tq is not None and tq.is_valid():
                mark_px = tq.bid1
            elif tq is not None and tq.last_px > 0.0:
                mark_px = tq.last_px
            else:
                mark_px = pos.entry_price
            unrealized += pos.qty * (mark_px - pos.entry_price)
        return max(1.0, self.state.shadow_cash_balance_usd + unrealized)

    def _reconcile_shadow_sync(self, now_ms: int) -> None:
        assert self.engine is not None
        mtm_eq = self._compute_shadow_mtm_equity()
        self.engine.check_day_rollover_and_equity_halts(
            mtm_eq,
            self.state.shadow_cash_balance_usd,
            now_ms,
            daily_halt_usd_cap=self._eff_daily_halt_usd(),
        )
        self._shadow_last_mtm_eq = self.state.equity_usd
        cb_active, cb_reason, cb_metrics = self.engine.evaluate_systemic_cb(now_ms)
        self._cb_active, self._cb_reason, self._cb_metrics = cb_active, cb_reason, cb_metrics
        if cb_active or self.state.day_new_entry_halted or self.state.emergency_paused:
            self.state.armed_entries.clear()
        for expired in self.engine.expired_armed_entries(now_ms):
            self.state.armed_entries.pop(expired.symbol, None)
        # Simulate passive fills & exits against live tickers in Shadow mode.
        for sym in list(self.state.armed_entries.keys()):
            armed = self.state.armed_entries[sym]
            tq = self.engine.tickers.get(sym)
            if tq is not None and tq.is_valid() and tq.last_px < armed.limit_price:
                self.state.armed_entries.pop(sym, None)
                pos = self.engine.build_open_position(sym, armed.qty, armed.limit_price, now_ms)
                self.state.open_positions[sym] = pos
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "shadow_position_opened",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "symbol": sym,
                        "qty": pos.qty,
                        "entry_price": pos.entry_price,
                        "tp_price": pos.tp_price,
                    },
                )
        closed_any = False
        for sym in list(self.state.open_positions.keys()):
            pos = self.state.open_positions[sym]
            tq = self.engine.tickers.get(sym)
            if tq is None or not tq.is_valid():
                continue
            closed_px: Optional[float] = None
            reason: Optional[str] = None
            fee_rate = 0.00075
            if self.state.emergency_paused:
                reason = self.state.emergency_pause_reason or "emergency_flatten"
                closed_px = tq.bid1
            else:
                reason = self.engine.evaluate_position_exit(pos, now_ms)
                if reason == "catastrophic_sl":
                    closed_px = min(tq.bid1, pos.sl_price)
                    self.state.sl_hits += 1
                elif tq.last_px > pos.tp_price:
                    reason = "tp_passive"
                    closed_px = pos.tp_price
                    fee_rate = 0.0004
                    self.state.tp_hits += 1
                elif reason == "ttl_60m":
                    closed_px = tq.bid1
                    self.state.ttl_hits += 1
            if closed_px is not None and reason is not None:
                closed_any = True
                self.state.open_positions.pop(sym, None)
                gross = pos.qty * (closed_px - pos.entry_price)
                fee = pos.qty * pos.entry_price * fee_rate
                net = gross - fee
                self.state.total_trades += 1
                if net > 0.0:
                    self.state.win_trades += 1
                self.state.cumulative_volume_usd += pos.qty * (pos.entry_price + closed_px)
                self.state.cumulative_realized_pnl_usd += net
                self.state.symbol_cooldown_until_ms[sym] = now_ms + self.spec.symbol_cooldown_seconds * 1000
                self.state.shadow_cash_balance_usd = max(1.0, self.state.shadow_cash_balance_usd + net)
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "shadow_position_closed",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "symbol": sym,
                        "reason": reason,
                        "entry_price": pos.entry_price,
                        "exit_price": closed_px,
                        "net_usd": round(net, 4),
                    },
                )
        if closed_any:
            mtm_after = self._compute_shadow_mtm_equity()
            self.engine.check_day_rollover_and_equity_halts(
                mtm_after,
                self.state.shadow_cash_balance_usd,
                now_ms,
                daily_halt_usd_cap=self._eff_daily_halt_usd(),
            )
            self._shadow_last_mtm_eq = self.state.equity_usd
        self.state.last_reconcile_ms = now_ms
        self._reconcile_healthy = True
        _persist_all(self.state_dir, self.engine, self.spec, now_ms, cb_active, cb_reason, cb_metrics)

    async def _maybe_arm_entry(self, sym: str, now_ms: int) -> None:
        assert self.engine is not None
        if self._stop_event.is_set() or self._order_lock.locked():
            return
        async with self._order_lock:
            if self._stop_event.is_set():
                return
            if not self._is_reconcile_fresh(now_ms):
                return
            if self._unsettled_short_symbols:
                return
            if self.mode == ExecutionMode.LIVE_SMALL:
                if self.state.equity_usd < self.spec.min_nav_usd or (
                    self.envelope is not None and self.state.equity_usd > self.envelope.max_nav_usd
                ):
                    return
            env_block, _ = self._envelope_expiry_state(now_ms)
            if env_block:
                return
            intent = self.engine.evaluate_entry_candidate(
                sym,
                now_ms,
                max_concurrent_cap=self._eff_max_concurrent(),
                max_order_usd_cap=self._eff_max_order_usd(),
                in_flight_symbols=frozenset(self._in_flight | self._unsettled_short_symbols),
            )
            if intent is None:
                return
            self._in_flight.add(sym)
            try:
                link_id = _unique_link_id(ENTRY_LINK_PREFIX, sym)
                if self.mode == ExecutionMode.LIVE_SMALL:
                    assert self.private_client is not None
                    inst = self.instruments[sym]
                    # Reserve concurrency slot via pending orderLinkId BEFORE submitting HTTP create
                    # so a dropped/timed-out response after Bybit accepted the order NEVER frees the slot!
                    pending_entry = ArmedEntryOrder(
                        symbol=sym,
                        order_id="",
                        order_link_id=link_id,
                        limit_price=intent.limit_price,
                        qty=intent.qty,
                        anchor_mid=intent.anchor_mid,
                        armed_at_ms=now_ms,
                        expires_at_ms=intent.expires_at_ms,
                    )
                    self.state.armed_entries[sym] = pending_entry
                    try:
                        oid, st_str = await self._run_tracked_thread(
                            self.private_client.place_post_only_limit,
                            symbol=sym,
                            side="Buy",
                            qty=intent.qty,
                            price=intent.limit_price,
                            reduce_only=False,
                            order_link_id=link_id,
                            inst=inst,
                            nav_usd=self.state.equity_usd,
                        )
                    except Exception as exc:
                        # Create outcome is ambiguous: retain pending placeholder in armed_entries AND
                        # fail closed on new entries until reconciliation verifies exchange state!
                        self._reconcile_healthy = False
                        append_jsonl(
                            self.ledger_path,
                            {
                                "event": "entry_create_outcome_unknown",
                                "timestamp_utc": utc_iso_str(now_ms),
                                "symbol": sym,
                                "order_link_id": link_id,
                                "error": str(exc)[:200],
                            },
                        )
                        return
                    if st_str in ("Cancelled", "Rejected"):
                        self.state.armed_entries.pop(sym, None)
                    else:
                        pending_entry.order_id = oid
                        self.state.armed_entries[sym] = pending_entry
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "entry_quote_armed",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "order_id": oid,
                            "status": st_str,
                            "limit_price": intent.limit_price,
                            "qty": intent.qty,
                            "notional_usd": intent.notional_usd,
                            "anchor_mid": intent.anchor_mid,
                            "trigger_drop_bps": intent.trigger_drop_bps,
                        },
                    )
                else:
                    self.state.armed_entries[sym] = ArmedEntryOrder(
                        symbol=sym,
                        order_id=f"shadow-{link_id}",
                        order_link_id=link_id,
                        limit_price=intent.limit_price,
                        qty=intent.qty,
                        anchor_mid=intent.anchor_mid,
                        armed_at_ms=now_ms,
                        expires_at_ms=intent.expires_at_ms,
                    )
                    append_jsonl(
                        self.ledger_path,
                        {
                            "event": "shadow_entry_armed",
                            "timestamp_utc": utc_iso_str(now_ms),
                            "symbol": sym,
                            "limit_price": intent.limit_price,
                            "qty": intent.qty,
                            "trigger_drop_bps": intent.trigger_drop_bps,
                        },
                    )
            finally:
                self._in_flight.discard(sym)

    async def _handle_ws_message(self, raw_text: str) -> None:
        assert self.engine is not None
        try:
            msg = json.loads(raw_text)
        except json.JSONDecodeError:
            return
        topic = str(msg.get("topic") or "")
        data = msg.get("data")
        now_ms = _now_ms()
        if not topic or data is None:
            return

        if topic.startswith("tickers."):
            sym = topic.split(".", 1)[1]
            if isinstance(data, Mapping):
                bid1 = float(data.get("bid1Price") or 0.0)
                ask1 = float(data.get("ask1Price") or 0.0)
                last_px = float(data.get("lastPrice") or 0.0)
                self.engine.update_ticker(sym, bid1, ask1, last_px, now_ms)
                # Fast-path O(1) gate: skip coroutine & lock overhead unless quote changed and crossed -trigger_arm_bps.
                if (bid1 > 0.0 or ask1 > 0.0 or last_px > 0.0) and self.engine.is_entry_price_trigger_hot(
                    sym, now_ms
                ):
                    await self._maybe_arm_entry(sym, now_ms)
        elif topic.startswith("kline.1."):
            sym = topic.split(".", 2)[2]
            rows = data if isinstance(data, list) else [data]
            appended = False
            for row in rows:
                if isinstance(row, Mapping) and bool(row.get("confirm")):
                    bar = Bar1m(
                        ts_ms=int(row["start"]),
                        open=float(row["open"]),
                        high=float(row["high"]),
                        low=float(row["low"]),
                        close=float(row["close"]),
                    )
                    if self.engine.append_closed_bar(sym, bar):
                        appended = True
            if appended:
                self.state.ws_last_msg_ms = now_ms
                cb_active, cb_reason, cb_metrics = self.engine.evaluate_systemic_cb(now_ms)
                self._cb_active, self._cb_reason, self._cb_metrics = cb_active, cb_reason, cb_metrics

    async def _ws_loop(self) -> None:
        assert self.engine is not None
        topics: List[str] = []
        for sym in self.engine.all_tracked:
            topics.append(f"tickers.{sym}")
            topics.append(f"kline.1.{sym}")

        backoff = 1.0
        had_disconnect = False
        while not self._stop_event.is_set():
            ws = AsyncWebSocketClient(self.ws_url, allowed_hosts=ALLOWED_BYBIT_WS_HOSTS)
            try:
                await ws.connect()
                # Subscribe in chunks of 10 topics (Bybit V5 linear public WS limit).
                for idx in range(0, len(topics), 10):
                    chunk = topics[idx : idx + 10]
                    await ws.send_text(json.dumps({"op": "subscribe", "args": chunk}))
                if had_disconnect or not self.engine.is_warmed_up(_now_ms())[0]:
                    self._last_backfill_attempt_ms = _now_ms()
                    self._schedule_backfill_task(list(self.engine.all_tracked))
                    had_disconnect = False
                backoff = 1.0
                last_ping = time.monotonic()
                while not self._stop_event.is_set():
                    if time.monotonic() - last_ping >= 18.0:
                        await ws.send_text(json.dumps({"op": "ping"}))
                        last_ping = time.monotonic()
                    try:
                        txt = await ws.recv_text(timeout=5.0)
                    except asyncio.TimeoutError:
                        continue
                    await self._handle_ws_message(txt)
            except (
                WebSocketError,
                asyncio.IncompleteReadError,
                EOFError,
                ConnectionError,
                OSError,
                asyncio.TimeoutError,
            ) as exc:
                had_disconnect = True
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "ws_disconnected",
                        "timestamp_utc": utc_iso_str(_now_ms()),
                        "error": str(exc)[:200],
                    },
                )
            finally:
                await ws.close()

            if self._stop_event.is_set():
                break
            try:
                await asyncio.wait_for(self._stop_event.wait(), timeout=backoff)
            except asyncio.TimeoutError:
                pass
            backoff = min(backoff * 2.0, 15.0)

    async def _reconcile_loop(self) -> None:
        while not self._stop_event.is_set():
            try:
                async with self._order_lock:
                    if self._stop_event.is_set():
                        break
                    now_ms = _now_ms()
                    if self.mode == ExecutionMode.LIVE_SMALL:
                        await self._run_tracked_thread(self._reconcile_live_sync, now_ms)
                    else:
                        self._reconcile_shadow_sync(now_ms)
            except Exception as exc:
                self._reconcile_healthy = False
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "reconcile_error",
                        "timestamp_utc": utc_iso_str(_now_ms()),
                        "error": str(exc)[:300],
                    },
                )
            # Schedule off-lock kline backfill AFTER risk reconciliation so missing bars never delay exits.
            if (
                self.engine is not None
                and not self._stop_event.is_set()
                and not self.state.emergency_paused
                and not self.engine.is_warmed_up(_now_ms())[0]
                and (_now_ms() - self._last_backfill_attempt_ms) >= 30_000
            ):
                self._last_backfill_attempt_ms = _now_ms()
                self._schedule_backfill_task()
            try:
                await asyncio.wait_for(self._stop_event.wait(), timeout=self.reconcile_interval_sec)
            except asyncio.TimeoutError:
                pass

    async def run(self, max_runtime_seconds: Optional[float] = None) -> Dict[str, Any]:
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGINT, signal.SIGTERM):
            try:
                loop.add_signal_handler(sig, self._stop_event.set)
            except NotImplementedError:
                pass

        await self._run_tracked_thread(self.warmup_sync)

        ws_task = asyncio.create_task(self._ws_loop(), name="deep_wick_ws_loop")
        rec_task = asyncio.create_task(self._reconcile_loop(), name="deep_wick_reconcile_loop")
        stop_task = asyncio.create_task(self._stop_event.wait(), name="deep_wick_stop_wait")

        task_failure: Optional[BaseException] = None
        try:
            done, _pending = await asyncio.wait(
                {ws_task, rec_task, stop_task},
                timeout=max_runtime_seconds if (max_runtime_seconds is not None and max_runtime_seconds > 0) else None,
                return_when=asyncio.FIRST_COMPLETED,
            )
            if not done:
                self._stop_event.set()
            else:
                for finished in done:
                    if finished in (ws_task, rec_task) and not self._stop_event.is_set():
                        exc = finished.exception() if not finished.cancelled() else None
                        task_failure = exc or RuntimeError(f"background task {finished.get_name()} exited unexpectedly")
                        self._stop_event.set()
                        append_jsonl(
                            self.ledger_path,
                            {
                                "event": "background_task_failed",
                                "timestamp_utc": utc_iso_str(_now_ms()),
                                "task": finished.get_name(),
                                "error": str(task_failure)[:300],
                            },
                        )
        finally:
            self._stop_event.set()
            stop_task.cancel()
            ws_task.cancel()
            rec_task.cancel()
            tasks_to_await: List[asyncio.Task[Any]] = [ws_task, rec_task, stop_task]
            if self._backfill_task is not None:
                self._backfill_task.cancel()
                tasks_to_await.append(self._backfill_task)
            await asyncio.gather(*tasks_to_await, return_exceptions=True)
            # Wait for ALL in-flight executor threads (e.g. place_post_only_limit) to finish BEFORE shutdown cancel!
            if self._inflight_futures:
                await asyncio.gather(*list(self._inflight_futures), return_exceptions=True)

        # Graceful shutdown: cancel resting entry orders, then run a final live reconciliation
        # pass to adopt and protect any entry filled right before cancellation completed!
        now_ms = _now_ms()
        async with self._order_lock:
            if self.mode == ExecutionMode.LIVE_SMALL and self.private_client is not None:
                cancelled = await asyncio.to_thread(self.private_client.cancel_all_open_orders, entry_only=True)
                await asyncio.to_thread(self._reconcile_live_sync, now_ms)
                self.state.armed_entries.clear()
                append_jsonl(
                    self.ledger_path,
                    {
                        "event": "graceful_shutdown",
                        "timestamp_utc": utc_iso_str(now_ms),
                        "cancelled_entry_orders": cancelled,
                        "open_positions_protected": len(self.state.open_positions),
                    },
                )
            assert self.engine is not None
            final_status = _persist_all(
                self.state_dir,
                self.engine,
                self.spec,
                now_ms,
                self._cb_active,
                self._cb_reason,
                self._cb_metrics,
            )
        if task_failure is not None:
            raise task_failure
        return final_status


def run_preflight(
    *,
    profile: StrategyProfile,
    envelope_path: Path,
    state_dir: Path,
    allow_existing_positions: bool = False,
) -> Dict[str, Any]:
    spec = spec_for_profile(profile)
    env = load_envelope(envelope_path)
    state_path = state_dir / "state.json"
    if state_path.exists() or state_path.is_symlink():
        st = RuntimeState.from_dict(json.loads(safe_read_text(state_path)))
        if st.profile != profile.value:
            raise EnvelopeError(f"state.json profile '{st.profile}' != expected '{profile.value}'")
        if st.mode != ExecutionMode.LIVE_SMALL.value:
            raise EnvelopeError(
                f"state.json mode '{st.mode}' != expected '{ExecutionMode.LIVE_SMALL.value}'; refuse cross-mode state reuse"
            )
        if st.emergency_paused:
            raise EnvelopeError(
                f"state.json is emergency_paused ({st.emergency_pause_reason}); resolve before activating"
            )

    priv = BybitV5PrivateClient(
        envelope=env,
        profile=profile,
        spec=spec,
        confirm_live_small=False,
    )
    acct_id, eq, avail = priv.verify_account_and_envelope(allow_nav_above_cap=False)
    open_orders = priv.fetch_open_orders()
    open_positions = priv.fetch_open_positions()
    if open_orders:
        raise EnvelopeError(f"preflight rejected: {len(open_orders)} open linear orders on account")
    if open_positions and not allow_existing_positions:
        raise EnvelopeError(f"preflight rejected: {len(open_positions)} open linear positions on account")

    pub = BybitV5PublicClient()
    all_syms = (spec.market_ref_symbol,) + spec.universe
    insts = pub.fetch_instruments_info(all_syms)
    tickers = pub.fetch_tickers(all_syms)
    if spec.market_ref_symbol not in insts or spec.market_ref_symbol not in tickers:
        raise EnvelopeError(f"preflight rejected: {spec.market_ref_symbol} unavailable on Bybit")
    eligible = [
        s
        for s in spec.universe
        if s in insts
        and s in tickers
        and max(insts[s].min_order_qty * 0.5 * (tickers[s][0] + tickers[s][1]), insts[s].min_notional_usd)
        <= spec.clip_usd
    ]
    if len(eligible) < spec.min_ready_universe_symbols:
        raise EnvelopeError(
            f"preflight rejected: eligible universe {len(eligible)} < {spec.min_ready_universe_symbols}"
        )

    return {
        "event": "deep_wick_live_small_preflight_ok",
        "timestamp_utc": utc_iso_str(_now_ms()),
        "profile": profile.value,
        "spec_sha256": spec_sha256(profile),
        "envelope_id": env.envelope_id,
        "account_id": acct_id,
        "one_way_mode_verified": True,
        "live_equity_usd": round(eq, 4),
        "available_balance_usd": round(avail, 4),
        "max_nav_usd": env.max_nav_usd,
        "max_order_usd": env.max_order_usd,
        "max_concurrent": env.max_concurrent,
        "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
        "eligible_universe_count": len(eligible),
        "open_orders_count": len(open_orders),
        "open_positions_count": len(open_positions),
        "live_orders_submitted": 0,
    }


def run_flatten(
    *,
    profile: StrategyProfile,
    envelope_path: Path,
    state_dir: Path,
    confirm_live_small: bool,
    reason: str = "operator_requested_flatten",
    public_client: Optional[BybitV5PublicClient] = None,
    private_client: Optional[BybitV5PrivateClient] = None,
    sleep_sec: float = 1.0,
) -> Dict[str, Any]:
    if not confirm_live_small:
        raise EnvelopeError("flatten requires --confirm-live-small")
    spec = spec_for_profile(profile)
    env = load_envelope(envelope_path)
    priv = private_client or BybitV5PrivateClient(
        envelope=env,
        profile=profile,
        spec=spec,
        confirm_live_small=True,
    )
    acct_id, eq, _avail = priv.verify_account_and_envelope(allow_nav_above_cap=True)
    pub = public_client or BybitV5PublicClient()

    lock_fp = _acquire_state_lock(state_dir)
    try:
        st = _load_or_init_state(state_dir, profile, ExecutionMode.LIVE_SMALL)
        cancelled_total = priv.cancel_all_open_orders(entry_only=False)
        st.armed_entries.clear()
        submitted = 0
        last_insts: Dict[str, InstrumentMeta] = {}
        last_tickers: Dict[str, Tuple[float, float, float]] = {}
        for _attempt in range(3):
            ex_pos = priv.fetch_open_positions()
            if not ex_pos:
                break
            syms = list(ex_pos.keys())
            insts = pub.fetch_instruments_info(syms)
            tickers = pub.fetch_tickers(syms)
            last_insts.update(insts)
            last_tickers.update(tickers)
            for sym, (signed_qty, _avg_px, _mark_px) in ex_pos.items():
                inst = insts.get(sym)
                tk = tickers.get(sym)
                if inst is None or tk is None:
                    continue
                side = "Sell" if signed_qty > 0 else "Buy"
                tracked_pos = st.open_positions.get(sym) if signed_qty > 0 else None
                if tracked_pos is not None:
                    tracked_pos.pending_exit_reason = tracked_pos.pending_exit_reason or reason
                slip = min(spec.max_slippage_bps, env.max_slippage_bps) * 1e-4
                cap_ref_px = max(tk[0], tk[1]) * (1.0 + slip) + inst.tick_size
                chunks = slice_qty_for_order_cap(
                    abs(signed_qty), cap_ref_px, inst, min(spec.max_order_usd_cap, env.max_order_usd)
                )
                for idx, ch_qty in enumerate(chunks):
                    oid, st_str, ex_q, ex_px = priv.place_ioc_reduce_only(
                        symbol=sym,
                        side=side,
                        qty=ch_qty,
                        bid1=tk[0],
                        ask1=tk[1],
                        inst=inst,
                        order_link_id=_unique_link_id(EXIT_LINK_PREFIX, f"flt{idx}{sym[:5]}"),
                        nav_usd=eq,
                    )
                    submitted += 1
                    if tracked_pos is not None:
                        tracked_pos.last_exit_order_id = oid
                        _account_exit_order_fill_on_pos(
                            tracked_pos, oid, ex_q, ex_px, is_taker=True, qty_step=inst.qty_step
                        )
                        atomic_write_json(state_dir / "state.json", st.to_dict(), mode=0o600)
                    append_jsonl(
                        state_dir / "ledger.jsonl",
                        {
                            "event": "operator_flatten_order",
                            "timestamp_utc": utc_iso_str(_now_ms()),
                            "symbol": sym,
                            "side": side,
                            "order_id": oid,
                            "status": st_str,
                            "exec_qty": ex_q,
                            "avg_price": ex_px,
                            "reason": reason,
                        },
                    )
            if sleep_sec > 0.0:
                time.sleep(sleep_sec)

        rem_orders = priv.fetch_open_orders()
        rem_pos = priv.fetch_open_positions()
        eq_after, avail_after = priv.fetch_wallet_equity()

        # Reconcile every confirmed-closed tracked position BEFORE removing from st.open_positions!
        now_close_ms = _now_ms()
        for sym in list(st.open_positions.keys()):
            if sym in rem_pos and abs(rem_pos[sym][0]) > 0.0:
                rem_signed = rem_pos[sym][0]
                if rem_signed > 0.0 and rem_signed < st.open_positions[sym].qty:
                    st.open_positions[sym].unattributed_closed_qty += st.open_positions[sym].qty - rem_signed
                    st.open_positions[sym].qty = rem_signed
                continue
            pos = st.open_positions[sym]
            inst = last_insts.get(sym)
            qty_step = inst.qty_step if inst is not None else 1e-8
            for oid in list(pos.exit_order_accounted_qty.keys()):
                if (pos.qty + pos.unattributed_closed_qty) <= 0.0:
                    break
                _st_s, eq_ord, ap_ord = priv.fetch_order_status(sym, oid)
                _account_exit_order_fill_on_pos(
                    pos, oid, eq_ord, ap_ord, is_taker=True, qty_step=qty_step
                )
            residual_qty = pos.qty + pos.unattributed_closed_qty
            fallback_px = pos.entry_price
            if sym in last_tickers and last_tickers[sym][2] > 0.0:
                fallback_px = last_tickers[sym][2]
            if residual_qty > 0.0:
                if pos.last_exit_order_id:
                    _st_s, eq_ord, ap_ord = priv.fetch_order_status(sym, pos.last_exit_order_id)
                    if eq_ord > 0.0 and ap_ord > 0.0:
                        fallback_px = ap_ord
                entry_cost = residual_qty * pos.entry_price
                exit_notional = residual_qty * fallback_px
                fee = entry_cost * 0.0002 + exit_notional * 0.00055
                pos.cum_closed_qty += residual_qty
                pos.cum_entry_cost_closed_usd += entry_cost
                pos.cum_exit_notional_usd += exit_notional
                pos.cum_exit_fee_usd += fee
                pos.qty = 0.0
                pos.unattributed_closed_qty = 0.0
            total_closed_qty = pos.cum_closed_qty
            total_entry_cost = pos.cum_entry_cost_closed_usd
            total_exit_notional = pos.cum_exit_notional_usd
            total_fee = pos.cum_exit_fee_usd
            eff_exit_px = total_exit_notional / total_closed_qty if total_closed_qty > 0.0 else fallback_px
            est_net = (total_exit_notional - total_entry_cost) - total_fee
            total_vol = total_entry_cost + total_exit_notional
            st.total_trades += 1
            if est_net > 0.0:
                st.win_trades += 1
            st.cumulative_volume_usd += total_vol
            st.cumulative_realized_pnl_usd += est_net
            st.symbol_cooldown_until_ms[sym] = now_close_ms + spec.symbol_cooldown_seconds * 1000
            st.open_positions.pop(sym, None)
            append_jsonl(
                state_dir / "ledger.jsonl",
                {
                    "event": "position_closed",
                    "timestamp_utc": utc_iso_str(now_close_ms),
                    "symbol": sym,
                    "reason": pos.pending_exit_reason or reason,
                    "qty": total_closed_qty,
                    "entry_price": pos.entry_price,
                    "exit_price": round(eff_exit_px, 8),
                    "volume_usd": round(total_vol, 4),
                    "est_net_usd": round(est_net, 4),
                    "hold_sec": max(0, (now_close_ms - pos.opened_at_ms) // 1000),
                },
            )

        st.equity_usd = eq_after
        st.available_balance_usd = avail_after
        st.emergency_paused = True
        st.emergency_pause_reason = reason
        st.day_new_entry_halted = True
        st.day_halt_reason = reason
        atomic_write_json(state_dir / "state.json", st.to_dict(), mode=0o600)

        summary = {
            "event": "deep_wick_live_small_flattened",
            "timestamp_utc": utc_iso_str(_now_ms()),
            "account_id": acct_id,
            "profile": profile.value,
            "cancelled_open_orders": cancelled_total,
            "flatten_orders_submitted": submitted,
            "remaining_open_orders": len(rem_orders),
            "remaining_open_positions": len(rem_pos),
            "equity_usd": round(eq_after, 4),
            "available_balance_usd": round(avail_after, 4),
            "emergency_paused": True,
            "reason": reason,
        }
        atomic_write_json(state_dir / "status.json", summary, mode=0o644)
        if rem_orders or rem_pos:
            raise EnvelopeError(
                f"flatten incomplete: {len(rem_orders)} open orders, {len(rem_pos)} open positions remaining"
            )
        return summary
    finally:
        lock_fp.close()


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Monday Deep Wick LiveSmall runtime CLI")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_spec = sub.add_parser("verify-spec")
    p_spec.add_argument(
        "--profile",
        choices=[p.value for p in StrategyProfile],
        default=StrategyProfile.DEEP_WICK_180_MICRO.value,
    )

    p_pre = sub.add_parser("preflight")
    p_pre.add_argument("--profile", choices=[p.value for p in StrategyProfile], required=True)
    p_pre.add_argument("--envelope", required=True)
    p_pre.add_argument("--state-dir", required=True)
    p_pre.add_argument("--allow-existing-positions", action="store_true")

    p_run = sub.add_parser("run")
    p_run.add_argument("--mode", choices=[m.value for m in ExecutionMode], default=ExecutionMode.SHADOW.value)
    p_run.add_argument(
        "--profile",
        choices=[p.value for p in StrategyProfile],
        default=StrategyProfile.DEEP_WICK_180_MICRO.value,
    )
    p_run.add_argument("--state-dir", required=True)
    p_run.add_argument("--envelope", default=None)
    p_run.add_argument("--confirm-live-small", action="store_true")
    p_run.add_argument("--max-runtime-seconds", type=float, default=None)

    p_flt = sub.add_parser("flatten")
    p_flt.add_argument("--profile", choices=[p.value for p in StrategyProfile], required=True)
    p_flt.add_argument("--envelope", required=True)
    p_flt.add_argument("--state-dir", required=True)
    p_flt.add_argument("--confirm-live-small", action="store_true")
    p_flt.add_argument("--reason", default="operator_requested_flatten")

    args = parser.parse_args(argv)
    try:
        if args.cmd == "verify-spec":
            prof = StrategyProfile(args.profile)
            out = {
                "event": "spec_verified",
                "profile": prof.value,
                "spec_version": SPEC_VERSION,
                "spec_sha256": spec_sha256(prof),
                "spec": canonical_spec_dict(prof),
            }
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.cmd == "preflight":
            out = run_preflight(
                profile=StrategyProfile(args.profile),
                envelope_path=Path(args.envelope),
                state_dir=Path(args.state_dir),
                allow_existing_positions=bool(args.allow_existing_positions),
            )
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        if args.cmd == "flatten":
            out = run_flatten(
                profile=StrategyProfile(args.profile),
                envelope_path=Path(args.envelope),
                state_dir=Path(args.state_dir),
                confirm_live_small=bool(args.confirm_live_small),
                reason=str(args.reason),
            )
            print(json.dumps(out, indent=2, sort_keys=True))
            return 0

        prof = StrategyProfile(args.profile)
        mode = ExecutionMode(args.mode)
        state_dir = Path(args.state_dir)
        lock_fp = _acquire_state_lock(state_dir)
        try:
            priv: Optional[BybitV5PrivateClient] = None
            env: Optional[LiveSmallEnvelope] = None
            if mode == ExecutionMode.LIVE_SMALL:
                if not args.confirm_live_small:
                    raise EnvelopeError("run --mode live_small requires --confirm-live-small")
                if not args.envelope:
                    raise EnvelopeError("run --mode live_small requires --envelope")
                env = load_envelope(Path(args.envelope))
                priv = BybitV5PrivateClient(
                    envelope=env,
                    profile=prof,
                    spec=spec_for_profile(prof),
                    confirm_live_small=True,
                )
            runner = DeepWickRunner(
                profile=prof,
                mode=mode,
                state_dir=state_dir,
                public_client=BybitV5PublicClient(),
                private_client=priv,
                envelope=env,
            )
            final_status = asyncio.run(runner.run(max_runtime_seconds=args.max_runtime_seconds))
            print(json.dumps(final_status, indent=2, sort_keys=True))
            return 0
        finally:
            lock_fp.close()
    except (EnvelopeError, RuntimeError) as exc:
        print(json.dumps({"event": "rejected_fail_closed", "error": str(exc)}, indent=2), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
