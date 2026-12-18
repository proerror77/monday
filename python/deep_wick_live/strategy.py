"""Pure-stdlib deterministic strategy, risk guard, and state store for Deep Wick LiveSmall."""

from __future__ import annotations

import datetime
import json
import math
import os
import secrets
import statistics
from collections import deque
from dataclasses import dataclass, field
from decimal import Decimal, ROUND_DOWN, ROUND_UP
from pathlib import Path
from typing import Any, Deque, Dict, List, Mapping, Optional, Sequence, Tuple

from .spec import DeepWickSpec, ExecutionMode


def utc_day_str(ts_ms: int) -> str:
    return datetime.datetime.fromtimestamp(ts_ms / 1000.0, tz=datetime.timezone.utc).strftime("%Y-%m-%d")


def utc_iso_str(ts_ms: int) -> str:
    return datetime.datetime.fromtimestamp(ts_ms / 1000.0, tz=datetime.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def _to_dec(val: float | str | Decimal) -> Decimal:
    return val if isinstance(val, Decimal) else Decimal(str(val))


def quantize_down(val: float, step: float) -> float:
    if not (math.isfinite(val) and math.isfinite(step) and val > 0.0 and step > 0.0):
        return 0.0
    d_val = _to_dec(val)
    d_step = _to_dec(step)
    units = (d_val / d_step).to_integral_value(rounding=ROUND_DOWN)
    return float(units * d_step)


def quantize_up(val: float, step: float) -> float:
    if not (math.isfinite(val) and math.isfinite(step) and val > 0.0 and step > 0.0):
        return 0.0
    d_val = _to_dec(val)
    d_step = _to_dec(step)
    units = (d_val / d_step).to_integral_value(rounding=ROUND_UP)
    return float(units * d_step)


def format_quantized(val: float | Decimal, step: float) -> str:
    d_step = _to_dec(step).normalize()
    d_val = _to_dec(val).quantize(d_step, rounding=ROUND_DOWN)
    text = format(d_val, "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    return text or "0"


@dataclass(frozen=True)
class InstrumentMeta:
    symbol: str
    tick_size: float
    qty_step: float
    min_order_qty: float
    min_notional_usd: float


@dataclass(frozen=True)
class Bar1m:
    ts_ms: int
    open: float
    high: float
    low: float
    close: float


@dataclass
class TickerQuote:
    bid1: float = 0.0
    ask1: float = 0.0
    last_px: float = 0.0
    updated_ms: int = 0

    def is_valid(self) -> bool:
        return (
            math.isfinite(self.bid1)
            and math.isfinite(self.ask1)
            and math.isfinite(self.last_px)
            and self.bid1 > 0.0
            and self.ask1 >= self.bid1
            and self.last_px > 0.0
        )


@dataclass(frozen=True)
class ArmEntryIntent:
    symbol: str
    limit_price: float
    qty: float
    notional_usd: float
    anchor_mid: float
    trigger_drop_bps: float
    expires_at_ms: int


@dataclass
class ArmedEntryOrder:
    symbol: str
    order_id: str
    order_link_id: str
    limit_price: float
    qty: float
    anchor_mid: float
    armed_at_ms: int
    expires_at_ms: int

    def to_dict(self) -> Dict[str, Any]:
        return {
            "symbol": self.symbol,
            "order_id": self.order_id,
            "order_link_id": self.order_link_id,
            "limit_price": self.limit_price,
            "qty": self.qty,
            "anchor_mid": self.anchor_mid,
            "armed_at_ms": self.armed_at_ms,
            "expires_at_ms": self.expires_at_ms,
        }

    @classmethod
    def from_dict(cls, d: Mapping[str, Any]) -> "ArmedEntryOrder":
        return cls(
            symbol=str(d["symbol"]),
            order_id=str(d["order_id"]),
            order_link_id=str(d.get("order_link_id", "")),
            limit_price=float(d["limit_price"]),
            qty=float(d["qty"]),
            anchor_mid=float(d["anchor_mid"]),
            armed_at_ms=int(d["armed_at_ms"]),
            expires_at_ms=int(d["expires_at_ms"]),
        )


@dataclass
class OpenPosition:
    symbol: str
    qty: float
    entry_price: float
    opened_at_ms: int
    tp_price: float
    sl_price: float
    deadline_ms: int
    tp_order_id: Optional[str] = None
    tp_order_price: Optional[float] = None
    tp_order_qty: float = 0.0
    pending_exit_reason: Optional[str] = None
    last_exit_order_id: Optional[str] = None
    cum_closed_qty: float = 0.0
    cum_entry_cost_closed_usd: float = 0.0
    cum_exit_notional_usd: float = 0.0
    cum_exit_fee_usd: float = 0.0
    unattributed_closed_qty: float = 0.0
    exit_order_accounted_qty: Dict[str, float] = field(default_factory=dict)
    exit_order_accounted_notional_usd: Dict[str, float] = field(default_factory=dict)

    def to_dict(self) -> Dict[str, Any]:
        return {
            "symbol": self.symbol,
            "qty": self.qty,
            "entry_price": self.entry_price,
            "opened_at_ms": self.opened_at_ms,
            "tp_price": self.tp_price,
            "sl_price": self.sl_price,
            "deadline_ms": self.deadline_ms,
            "tp_order_id": self.tp_order_id,
            "tp_order_price": self.tp_order_price,
            "tp_order_qty": self.tp_order_qty,
            "pending_exit_reason": self.pending_exit_reason,
            "last_exit_order_id": self.last_exit_order_id,
            "cum_closed_qty": self.cum_closed_qty,
            "cum_entry_cost_closed_usd": self.cum_entry_cost_closed_usd,
            "cum_exit_notional_usd": self.cum_exit_notional_usd,
            "cum_exit_fee_usd": self.cum_exit_fee_usd,
            "unattributed_closed_qty": self.unattributed_closed_qty,
            "exit_order_accounted_qty": dict(sorted(self.exit_order_accounted_qty.items())),
            "exit_order_accounted_notional_usd": dict(
                sorted(self.exit_order_accounted_notional_usd.items())
            ),
        }

    @classmethod
    def from_dict(cls, d: Mapping[str, Any]) -> "OpenPosition":
        return cls(
            symbol=str(d["symbol"]),
            qty=float(d["qty"]),
            entry_price=float(d["entry_price"]),
            opened_at_ms=int(d["opened_at_ms"]),
            tp_price=float(d["tp_price"]),
            sl_price=float(d["sl_price"]),
            deadline_ms=int(d["deadline_ms"]),
            tp_order_id=str(d["tp_order_id"]) if d.get("tp_order_id") else None,
            tp_order_price=float(d["tp_order_price"]) if d.get("tp_order_price") is not None else None,
            tp_order_qty=float(d.get("tp_order_qty", 0.0)),
            pending_exit_reason=(
                str(d["pending_exit_reason"]) if d.get("pending_exit_reason") else None
            ),
            last_exit_order_id=(
                str(d["last_exit_order_id"]) if d.get("last_exit_order_id") else None
            ),
            cum_closed_qty=float(d.get("cum_closed_qty", 0.0)),
            cum_entry_cost_closed_usd=float(d.get("cum_entry_cost_closed_usd", 0.0)),
            cum_exit_notional_usd=float(d.get("cum_exit_notional_usd", 0.0)),
            cum_exit_fee_usd=float(d.get("cum_exit_fee_usd", 0.0)),
            unattributed_closed_qty=float(d.get("unattributed_closed_qty", 0.0)),
            exit_order_accounted_qty={
                str(k): float(v) for k, v in (d.get("exit_order_accounted_qty") or {}).items()
            },
            exit_order_accounted_notional_usd={
                str(k): float(v)
                for k, v in (d.get("exit_order_accounted_notional_usd") or {}).items()
            },
        )


@dataclass
class RuntimeState:
    profile: str
    mode: str
    day_utc: str = ""
    day_start_equity_usd: float = 0.0
    equity_usd: float = 0.0
    available_balance_usd: float = 0.0
    peak_equity_usd: float = 0.0
    shadow_cash_balance_usd: float = 0.0
    day_new_entry_halted: bool = False
    day_halt_reason: Optional[str] = None
    emergency_paused: bool = False
    emergency_pause_reason: Optional[str] = None
    cb_blocked_until_ms: int = 0
    cb_last_reason: Optional[str] = None
    armed_entries: Dict[str, ArmedEntryOrder] = field(default_factory=dict)
    open_positions: Dict[str, OpenPosition] = field(default_factory=dict)
    symbol_cooldown_until_ms: Dict[str, int] = field(default_factory=dict)
    total_trades: int = 0
    win_trades: int = 0
    tp_hits: int = 0
    sl_hits: int = 0
    ttl_hits: int = 0
    cumulative_volume_usd: float = 0.0
    cumulative_realized_pnl_usd: float = 0.0
    started_at_utc: str = ""
    last_reconcile_ms: int = 0
    ws_last_msg_ms: int = 0

    def to_dict(self) -> Dict[str, Any]:
        return {
            "profile": self.profile,
            "mode": self.mode,
            "day_utc": self.day_utc,
            "day_start_equity_usd": round(self.day_start_equity_usd, 6),
            "equity_usd": round(self.equity_usd, 6),
            "available_balance_usd": round(self.available_balance_usd, 6),
            "peak_equity_usd": round(self.peak_equity_usd, 6),
            "shadow_cash_balance_usd": round(self.shadow_cash_balance_usd, 6),
            "day_new_entry_halted": self.day_new_entry_halted,
            "day_halt_reason": self.day_halt_reason,
            "emergency_paused": self.emergency_paused,
            "emergency_pause_reason": self.emergency_pause_reason,
            "cb_blocked_until_ms": self.cb_blocked_until_ms,
            "cb_last_reason": self.cb_last_reason,
            "armed_entries": {k: v.to_dict() for k, v in sorted(self.armed_entries.items())},
            "open_positions": {k: v.to_dict() for k, v in sorted(self.open_positions.items())},
            "symbol_cooldown_until_ms": dict(sorted(self.symbol_cooldown_until_ms.items())),
            "total_trades": self.total_trades,
            "win_trades": self.win_trades,
            "tp_hits": self.tp_hits,
            "sl_hits": self.sl_hits,
            "ttl_hits": self.ttl_hits,
            "cumulative_volume_usd": round(self.cumulative_volume_usd, 4),
            "cumulative_realized_pnl_usd": round(self.cumulative_realized_pnl_usd, 6),
            "started_at_utc": self.started_at_utc,
            "last_reconcile_ms": self.last_reconcile_ms,
            "ws_last_msg_ms": self.ws_last_msg_ms,
        }

    @classmethod
    def from_dict(cls, d: Mapping[str, Any]) -> "RuntimeState":
        return cls(
            profile=str(d["profile"]),
            mode=str(d["mode"]),
            day_utc=str(d.get("day_utc", "")),
            day_start_equity_usd=float(d.get("day_start_equity_usd", 0.0)),
            equity_usd=float(d.get("equity_usd", 0.0)),
            available_balance_usd=float(d.get("available_balance_usd", 0.0)),
            peak_equity_usd=float(d.get("peak_equity_usd", 0.0)),
            shadow_cash_balance_usd=float(d.get("shadow_cash_balance_usd", 0.0)),
            day_new_entry_halted=bool(d.get("day_new_entry_halted", False)),
            day_halt_reason=str(d["day_halt_reason"]) if d.get("day_halt_reason") else None,
            emergency_paused=bool(d.get("emergency_paused", False)),
            emergency_pause_reason=(
                str(d["emergency_pause_reason"]) if d.get("emergency_pause_reason") else None
            ),
            cb_blocked_until_ms=int(d.get("cb_blocked_until_ms", 0)),
            cb_last_reason=str(d["cb_last_reason"]) if d.get("cb_last_reason") else None,
            armed_entries={
                k: ArmedEntryOrder.from_dict(v)
                for k, v in (d.get("armed_entries") or {}).items()
            },
            open_positions={
                k: OpenPosition.from_dict(v)
                for k, v in (d.get("open_positions") or {}).items()
            },
            symbol_cooldown_until_ms={
                k: int(v) for k, v in (d.get("symbol_cooldown_until_ms") or {}).items()
            },
            total_trades=int(d.get("total_trades", 0)),
            win_trades=int(d.get("win_trades", 0)),
            tp_hits=int(d.get("tp_hits", 0)),
            sl_hits=int(d.get("sl_hits", 0)),
            ttl_hits=int(d.get("ttl_hits", 0)),
            cumulative_volume_usd=float(d.get("cumulative_volume_usd", 0.0)),
            cumulative_realized_pnl_usd=float(d.get("cumulative_realized_pnl_usd", 0.0)),
            started_at_utc=str(d.get("started_at_utc", "")),
            last_reconcile_ms=int(d.get("last_reconcile_ms", 0)),
            ws_last_msg_ms=int(d.get("ws_last_msg_ms", 0)),
        )


_O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
_O_DIRECTORY = getattr(os, "O_DIRECTORY", 0)
MAX_BAR_CLOSE_AGE_MS = 125_000


def _open_dir_nofollow(directory: Path) -> int:
    if directory.is_symlink():
        raise OSError(f"refusing to follow symlink directory: {directory}")
    directory.mkdir(parents=True, exist_ok=True)
    return os.open(directory, os.O_RDONLY | _O_DIRECTORY | _O_NOFOLLOW)


def safe_read_text(path: Path) -> str:
    """Read a regular file strictly without following symlinks."""
    dir_fd = _open_dir_nofollow(path.parent)
    try:
        fd = os.open(path.name, os.O_RDONLY | _O_NOFOLLOW, dir_fd=dir_fd)
        with os.fdopen(fd, "r", encoding="utf-8") as fp:
            return fp.read()
    finally:
        os.close(dir_fd)


def atomic_write_json(path: Path, payload: Mapping[str, Any], mode: int = 0o600) -> None:
    """Atomically write JSON via dirfd + O_CREAT|O_EXCL|O_NOFOLLOW temp file (symlink-safe)."""
    dir_fd = _open_dir_nofollow(path.parent)
    tmp_name = f".{path.name}.{os.getpid()}.{secrets.token_hex(8)}.tmp"
    created = False
    try:
        fd = os.open(
            tmp_name,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | _O_NOFOLLOW,
            mode,
            dir_fd=dir_fd,
        )
        created = True
        with os.fdopen(fd, "w", encoding="utf-8") as fp:
            json.dump(payload, fp, indent=2, sort_keys=True)
            fp.write("\n")
            fp.flush()
            os.fsync(fp.fileno())
            os.fchmod(fp.fileno(), mode)
        os.replace(tmp_name, path.name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
        created = False
    finally:
        if created:
            try:
                os.unlink(tmp_name, dir_fd=dir_fd)
            except OSError:
                pass
        os.close(dir_fd)


def append_jsonl(path: Path, record: Mapping[str, Any]) -> None:
    """Append a single JSONL line strictly without following symlinks."""
    dir_fd = _open_dir_nofollow(path.parent)
    try:
        fd = os.open(
            path.name,
            os.O_WRONLY | os.O_CREAT | os.O_APPEND | _O_NOFOLLOW,
            0o600,
            dir_fd=dir_fd,
        )
        with os.fdopen(fd, "a", encoding="utf-8") as fp:
            fp.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
            fp.flush()
    finally:
        os.close(dir_fd)


class DeepWickEngine:
    """Pure deterministic state machine for two-stage Deep Wick passive execution."""

    def __init__(
        self,
        spec: DeepWickSpec,
        state: RuntimeState,
        instruments: Mapping[str, InstrumentMeta],
        ring_len: int = 90,
    ) -> None:
        self.spec = spec
        self.state = state
        self.instruments: Dict[str, InstrumentMeta] = dict(instruments)
        self.universe_set = frozenset(spec.universe)
        self.all_tracked: Tuple[str, ...] = (spec.market_ref_symbol,) + spec.universe
        self.bars: Dict[str, Deque[Bar1m]] = {s: deque(maxlen=ring_len) for s in self.all_tracked}
        self.tickers: Dict[str, TickerQuote] = {s: TickerQuote() for s in self.all_tracked}

    def append_closed_bar(self, sym: str, bar: Bar1m) -> bool:
        ring = self.bars.get(sym)
        if ring is None:
            return False
        if not (
            math.isfinite(bar.open)
            and math.isfinite(bar.high)
            and math.isfinite(bar.low)
            and math.isfinite(bar.close)
            and bar.open > 0.0
            and bar.close > 0.0
            and bar.low > 0.0
            and bar.high >= bar.low
        ):
            return False
        if ring and bar.ts_ms <= ring[-1].ts_ms:
            return False
        ring.append(bar)
        return True

    def update_ticker(
        self,
        sym: str,
        bid1: float,
        ask1: float,
        last_px: float,
        now_ms: int,
        *,
        from_ws: bool = True,
    ) -> None:
        tq = self.tickers.get(sym)
        if tq is None:
            return
        if bid1 > 0.0 and math.isfinite(bid1):
            tq.bid1 = bid1
        if ask1 > 0.0 and math.isfinite(ask1):
            tq.ask1 = ask1
        if last_px > 0.0 and math.isfinite(last_px):
            tq.last_px = last_px
        tq.updated_ms = now_ms
        if from_ws and now_ms > self.state.ws_last_msg_ms:
            self.state.ws_last_msg_ms = now_ms

    def merge_backfilled_bars(self, sym: str, bars: Sequence[Bar1m]) -> int:
        """Merge REST-backfilled closed 1m bars into the ring while preserving chronological continuity."""
        ring = self.bars.get(sym)
        if ring is None:
            return 0
        by_ts: Dict[int, Bar1m] = {b.ts_ms: b for b in ring}
        added = 0
        for bar in bars:
            if not (
                math.isfinite(bar.open)
                and math.isfinite(bar.high)
                and math.isfinite(bar.low)
                and math.isfinite(bar.close)
                and bar.open > 0.0
                and bar.close > 0.0
                and bar.low > 0.0
                and bar.high >= bar.low
            ):
                continue
            if bar.ts_ms not in by_ts:
                added += 1
            by_ts[bar.ts_ms] = bar
        maxlen = ring.maxlen or 90
        ordered = [by_ts[ts] for ts in sorted(by_ts.keys())][-maxlen:]
        self.bars[sym] = deque(ordered, maxlen=maxlen)
        return added

    def has_contiguous_bar_window(
        self,
        sym: str,
        min_bars: int,
        now_ms: Optional[int] = None,
    ) -> bool:
        """Verify trailing min_bars form a gap-free 1m sequence and (if now_ms given) are fresh."""
        ring = self.bars.get(sym)
        if ring is None or len(ring) < min_bars:
            return False
        window = list(ring)[-min_bars:]
        for prev_bar, cur_bar in zip(window, window[1:]):
            if cur_bar.ts_ms - prev_bar.ts_ms != 60_000:
                return False
        if now_ms is not None:
            latest_ts = window[-1].ts_ms
            if latest_ts > now_ms + 5_000:
                return False
            close_age_ms = now_ms - (latest_ts + 60_000)
            if close_age_ms > MAX_BAR_CLOSE_AGE_MS:
                return False
        return True

    def symbols_needing_backfill(self, now_ms: int) -> List[str]:
        missing: List[str] = []
        if not self.has_contiguous_bar_window(
            self.spec.market_ref_symbol, self.spec.min_warmup_bars, now_ms
        ):
            missing.append(self.spec.market_ref_symbol)
        for sym in self.spec.universe:
            if not self.has_contiguous_bar_window(sym, 16, now_ms):
                missing.append(sym)
        return missing

    def is_warmed_up(self, now_ms: Optional[int] = None) -> Tuple[bool, Dict[str, int]]:
        btc_len = len(self.bars[self.spec.market_ref_symbol])
        btc_ok = self.has_contiguous_bar_window(
            self.spec.market_ref_symbol, self.spec.min_warmup_bars, now_ms
        )
        ready_alts = sum(
            1 for s in self.spec.universe if self.has_contiguous_bar_window(s, 16, now_ms)
        )
        ok = btc_ok and ready_alts >= self.spec.min_ready_universe_symbols
        return ok, {"btc_bars": btc_len, "btc_contiguous": int(btc_ok), "ready_alts": ready_alts}

    def evaluate_systemic_cb(self, now_ms: int) -> Tuple[bool, Optional[str], Dict[str, float]]:
        """Strictly causal cross-market waterfall circuit breaker (`cb_moderate`)."""
        ok, counts = self.is_warmed_up(now_ms)
        if not ok:
            return (
                True,
                f"kline_window_incomplete_or_stale(btc={counts['btc_bars']},btc_ok={counts['btc_contiguous']},alts={counts['ready_alts']})",
                {},
            )

        btc_bars = list(self.bars[self.spec.market_ref_symbol])
        btc_now = btc_bars[-1].close
        btc_15 = btc_bars[-16].close
        btc_60 = btc_bars[-61].close
        btc_r15m = (btc_now / btc_15 - 1.0) * 1e4
        btc_r60m = (btc_now / btc_60 - 1.0) * 1e4

        r15_list: List[float] = []
        wicks_15m = 0
        for sym in self.spec.universe:
            if not self.has_contiguous_bar_window(sym, 16, now_ms):
                continue
            b = list(self.bars[sym])
            r15 = (b[-1].close / b[-16].close - 1.0) * 1e4
            r15_list.append(r15)
            for bar in b[-15:]:
                drop_bp = (bar.low / bar.open - 1.0) * 1e4
                if drop_bp <= self.spec.cb_wick_drop_bps:
                    wicks_15m += 1

        if len(r15_list) < self.spec.min_ready_universe_symbols:
            return True, "insufficient_universe_r15", {}

        cs_frac_down = sum(1 for x in r15_list if x < 0.0) / float(len(r15_list))
        cs_med_r15 = float(statistics.median(r15_list))
        metrics = {
            "btc_r15m_bps": round(btc_r15m, 2),
            "btc_r60m_bps": round(btc_r60m, 2),
            "cs_frac_down_15m": round(cs_frac_down, 4),
            "cs_med_r15m_bps": round(cs_med_r15, 2),
            "wicks_15m": float(wicks_15m),
        }

        reasons: List[str] = []
        if btc_r15m <= self.spec.cb_btc_r15m_bps:
            reasons.append(f"btc_r15m={btc_r15m:.1f}bp")
        if btc_r60m <= self.spec.cb_btc_r60m_bps:
            reasons.append(f"btc_r60m={btc_r60m:.1f}bp")
        if cs_frac_down >= self.spec.cb_cs_frac_down_15m and cs_med_r15 <= self.spec.cb_cs_med_r15m_bps:
            reasons.append(f"breadth={cs_frac_down:.2f},med={cs_med_r15:.1f}bp")
        if wicks_15m >= self.spec.cb_wick_count_15m:
            reasons.append(f"wicks_15m={wicks_15m}")

        if reasons:
            until_ms = now_ms + self.spec.cb_cooldown_seconds * 1000
            if until_ms > self.state.cb_blocked_until_ms:
                self.state.cb_blocked_until_ms = until_ms
            self.state.cb_last_reason = ";".join(reasons)
            return True, self.state.cb_last_reason, metrics

        if now_ms < self.state.cb_blocked_until_ms:
            return True, f"cooldown({self.state.cb_last_reason})", metrics
        return False, None, metrics

    def check_day_rollover_and_equity_halts(
        self,
        live_equity_usd: float,
        available_balance_usd: float,
        now_ms: int,
        daily_halt_usd_cap: Optional[float] = None,
    ) -> Tuple[bool, bool]:
        """Update equity metrics and return (day_new_entry_halted, emergency_paused)."""
        if not (math.isfinite(live_equity_usd) and live_equity_usd > 0.0):
            self.state.emergency_paused = True
            self.state.emergency_pause_reason = f"invalid_live_equity({live_equity_usd})"
            return True, True

        day_now = utc_day_str(now_ms)
        if not self.state.day_utc:
            self.state.day_utc = day_now
            self.state.day_start_equity_usd = live_equity_usd
        elif day_now != self.state.day_utc:
            self.state.day_utc = day_now
            self.state.day_start_equity_usd = live_equity_usd
            self.state.day_new_entry_halted = False
            self.state.day_halt_reason = None

        self.state.equity_usd = live_equity_usd
        self.state.available_balance_usd = max(0.0, available_balance_usd)
        if live_equity_usd > self.state.peak_equity_usd:
            self.state.peak_equity_usd = live_equity_usd
        if self.state.day_start_equity_usd <= 0.0:
            self.state.day_start_equity_usd = live_equity_usd

        eff_daily_halt = (
            min(self.spec.daily_new_entry_halt_usd, daily_halt_usd_cap)
            if daily_halt_usd_cap is not None
            else self.spec.daily_new_entry_halt_usd
        )
        day_pnl = live_equity_usd - self.state.day_start_equity_usd
        dd_pct = (
            max(0.0, 1.0 - live_equity_usd / self.state.peak_equity_usd)
            if self.state.peak_equity_usd > 0.0
            else 0.0
        )

        if day_pnl <= -self.spec.emergency_daily_loss_usd:
            self.state.emergency_paused = True
            self.state.emergency_pause_reason = (
                f"emergency_daily_loss_{day_pnl:.2f}usd_le_-{self.spec.emergency_daily_loss_usd:.2f}"
            )
            self.state.day_new_entry_halted = True
            self.state.day_halt_reason = self.state.emergency_pause_reason
        elif dd_pct >= self.spec.emergency_account_dd_pct:
            self.state.emergency_paused = True
            self.state.emergency_pause_reason = (
                f"emergency_account_dd_{dd_pct*100:.2f}pct_ge_{self.spec.emergency_account_dd_pct*100:.1f}pct"
            )
            self.state.day_new_entry_halted = True
            self.state.day_halt_reason = self.state.emergency_pause_reason
        elif day_pnl <= -eff_daily_halt and not self.state.day_new_entry_halted:
            self.state.day_new_entry_halted = True
            self.state.day_halt_reason = f"daily_pnl_{day_pnl:.2f}usd_le_-{eff_daily_halt:.2f}usd"

        return self.state.day_new_entry_halted, self.state.emergency_paused

    def is_entry_price_trigger_hot(self, sym: str, now_ms: int) -> bool:
        """O(1) fail-closed pre-check before expensive cross-market CB & lock evaluation."""
        if sym not in self.universe_set:
            return False
        if self.state.emergency_paused or self.state.day_new_entry_halted:
            return False
        if now_ms < self.state.cb_blocked_until_ms:
            return False
        if self.state.ws_last_msg_ms <= 0 or (now_ms - self.state.ws_last_msg_ms) > self.spec.ws_stale_ms:
            return False
        if sym in self.state.open_positions or sym in self.state.armed_entries:
            return False
        if now_ms < self.state.symbol_cooldown_until_ms.get(sym, 0):
            return False
        tq = self.tickers.get(sym)
        if tq is None or not tq.is_valid():
            return False
        if (now_ms - tq.updated_ms) > self.spec.ticker_stale_ms:
            return False
        bars = self.bars.get(sym)
        if not bars or len(bars) < 2:
            return False
        last_bar = bars[-1]
        if (now_ms - (last_bar.ts_ms + 60_000)) > self.spec.anchor_max_age_ms:
            return False
        anchor_mid = last_bar.close
        if not (math.isfinite(anchor_mid) and anchor_mid > 0.0):
            return False
        drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4
        return drop_bps >= self.spec.trigger_arm_bps

    def evaluate_entry_candidate(
        self,
        sym: str,
        now_ms: int,
        *,
        max_concurrent_cap: Optional[int] = None,
        max_order_usd_cap: Optional[float] = None,
        in_flight_symbols: Optional[frozenset[str]] = None,
    ) -> Optional[ArmEntryIntent]:
        """Evaluate two-stage trigger-armed passive Buy entry for one symbol (fail-closed)."""
        # Run O(1) checks (including two-stage -trigger_arm_bps price gate) BEFORE scanning all 37 bar rings
        # so 99.99% of normal ticker deltas reject in ~1us without weakening any fail-closed invariant!
        if sym not in self.universe_set:
            return None
        if self.state.emergency_paused or self.state.day_new_entry_halted:
            return None
        if now_ms < self.state.cb_blocked_until_ms:
            return None
        if self.state.ws_last_msg_ms <= 0 or (now_ms - self.state.ws_last_msg_ms) > self.spec.ws_stale_ms:
            return None

        eff_max_conc = (
            min(self.spec.max_concurrent, max_concurrent_cap)
            if max_concurrent_cap is not None
            else self.spec.max_concurrent
        )
        in_flight = in_flight_symbols or frozenset()
        occupied = set(self.state.open_positions) | set(self.state.armed_entries) | set(in_flight)
        if sym in occupied:
            return None
        if len(occupied) >= eff_max_conc:
            return None
        if now_ms < self.state.symbol_cooldown_until_ms.get(sym, 0):
            return None

        inst = self.instruments.get(sym)
        if inst is None:
            return None
        tq = self.tickers.get(sym)
        if tq is None or not tq.is_valid():
            return None
        if (now_ms - tq.updated_ms) > self.spec.ticker_stale_ms:
            return None

        bars = self.bars.get(sym)
        if not bars or len(bars) < 2:
            return None
        last_bar = bars[-1]
        # Closed 1m bar timestamp is open_time; close_time is ts_ms + 60_000.
        if (now_ms - (last_bar.ts_ms + 60_000)) > self.spec.anchor_max_age_ms:
            return None
        anchor_mid = last_bar.close
        if not (math.isfinite(anchor_mid) and anchor_mid > 0.0):
            return None

        # Two-stage trigger: only arm exchange PostOnly bid once price dips past -trigger_arm_bps.
        drop_bps = (1.0 - tq.last_px / anchor_mid) * 1e4
        if drop_bps < self.spec.trigger_arm_bps:
            return None

        mid = 0.5 * (tq.bid1 + tq.ask1)
        spread_bps = (tq.ask1 - tq.bid1) / mid * 1e4
        if spread_bps > self.spec.max_entry_spread_bps:
            return None

        # Full causal multi-symbol continuity & systemic waterfall CB check on live trigger ticks.
        ok_warm, _ = self.is_warmed_up(now_ms)
        if not ok_warm:
            return None
        if not self.has_contiguous_bar_window(sym, 16, now_ms):
            return None
        cb_active, _, _ = self.evaluate_systemic_cb(now_ms)
        if cb_active:
            return None

        target_bid = anchor_mid * (1.0 - self.spec.depth_bps * 1e-4)
        # Never cross ask1; clamp to <= bid1 and quantize DOWN to tickSize.
        raw_bid = min(tq.bid1, target_bid)
        bid_px = quantize_down(raw_bid, inst.tick_size)
        if not (bid_px > 0.0 and bid_px < tq.ask1):
            return None
        # Verify tick rounding did not pull bid significantly above target depth.
        actual_depth_bps = (1.0 - bid_px / anchor_mid) * 1e4
        if actual_depth_bps < (self.spec.depth_bps - 2.0):
            return None

        eff_max_order = (
            min(self.spec.max_order_usd_cap, max_order_usd_cap)
            if max_order_usd_cap is not None
            else self.spec.max_order_usd_cap
        )
        eff_clip = min(self.spec.clip_usd, eff_max_order)
        qty = quantize_down(eff_clip / bid_px, inst.qty_step)
        notional = qty * bid_px
        if qty < inst.min_order_qty or notional < inst.min_notional_usd or notional > eff_max_order:
            return None

        return ArmEntryIntent(
            symbol=sym,
            limit_price=bid_px,
            qty=qty,
            notional_usd=round(notional, 4),
            anchor_mid=anchor_mid,
            trigger_drop_bps=round(drop_bps, 2),
            expires_at_ms=now_ms + self.spec.quote_ttl_seconds * 1000,
        )

    def build_open_position(
        self,
        sym: str,
        qty: float,
        entry_price: float,
        now_ms: int,
    ) -> OpenPosition:
        inst = self.instruments.get(sym)
        raw_tp = entry_price * (1.0 + self.spec.tp_bps * 1e-4)
        tp_px = quantize_up(raw_tp, inst.tick_size) if inst is not None else raw_tp
        sl_px = entry_price * (1.0 - self.spec.catastrophic_sl_bps * 1e-4)
        return OpenPosition(
            symbol=sym,
            qty=qty,
            entry_price=entry_price,
            opened_at_ms=now_ms,
            tp_price=tp_px,
            sl_price=sl_px,
            deadline_ms=now_ms + self.spec.ttl_seconds * 1000,
        )

    def evaluate_position_exit(
        self,
        pos: OpenPosition,
        now_ms: int,
        *,
        fresh_bid1: Optional[float] = None,
        mark_price: Optional[float] = None,
    ) -> Optional[str]:
        """Return 'catastrophic_sl' or 'ttl_60m' when immediate reduce-only exit is required."""
        candidates: List[float] = []
        tq = self.tickers.get(pos.symbol)
        if tq is not None and tq.is_valid() and (now_ms - tq.updated_ms) <= self.spec.ticker_stale_ms:
            candidates.append(min(tq.last_px, tq.bid1))
        if fresh_bid1 is not None and math.isfinite(fresh_bid1) and fresh_bid1 > 0.0:
            candidates.append(fresh_bid1)
        if mark_price is not None and math.isfinite(mark_price) and mark_price > 0.0:
            candidates.append(mark_price)
        if candidates and min(candidates) <= pos.sl_price:
            return "catastrophic_sl"
        if now_ms >= pos.deadline_ms:
            return "ttl_60m"
        return None

    def expired_armed_entries(self, now_ms: int) -> List[ArmedEntryOrder]:
        return [o for o in self.state.armed_entries.values() if now_ms >= o.expires_at_ms]
