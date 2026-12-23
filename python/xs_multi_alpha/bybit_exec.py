"""Execution adapters: ShadowBroker (default) and gated BybitV5LiveSmallBroker."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
import ssl
import tempfile
import time
import urllib.parse
import urllib.request
from dataclasses import asdict, dataclass
from decimal import Decimal, ROUND_CEILING, ROUND_DOWN
from typing import Callable, Collection, Dict, List, Mapping, Optional, Sequence, Tuple

ALLOWED_BYBIT_HOSTS = frozenset({"api.bybit.com", "api-testnet.bybit.com"})
_TLS_CONTEXT = ssl.create_default_context()


def _build_https_only_opener() -> urllib.request.OpenerDirector:
    """Build a strict HTTPS-only OpenerDirector (no FileHandler, HTTPHandler, or FTPHandler)."""
    opener = urllib.request.OpenerDirector()
    opener.add_handler(urllib.request.HTTPSHandler(context=_TLS_CONTEXT))
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    return opener


_HTTPS_OPENER = _build_https_only_opener()

from .market_data import InstrumentMeta
from .risk import (
    ExecutionMode,
    OrderIntent,
    PositionState,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)


def round_qty_down(qty: float, qty_step: str) -> float:
    """Round base quantity down to exact exchange lotSize step using Decimal."""
    if qty <= 0.0:
        return 0.0
    step = Decimal(qty_step)
    q_dec = Decimal(str(qty))
    units = (q_dec / step).to_integral_value(rounding=ROUND_DOWN)
    return float(units * step)


def round_price_to_tick(price: float, tick_size: str, side: str) -> float:
    """Round price to exchange tickSize (passive-safe: down for Buy, up for Sell)."""
    tick = Decimal(tick_size)
    p_dec = Decimal(str(price))
    if side == "Buy":
        units = (p_dec / tick).to_integral_value(rounding=ROUND_DOWN)
        return float(units * tick)
    units = (p_dec / tick).to_integral_value(rounding=ROUND_DOWN)
    cand = units * tick
    if cand < p_dec:
        cand += tick
    return float(cand)


def format_decimal_clean(val: float, step_str: str) -> str:
    """Format Decimal string with exact scale matching exchange step/tick."""
    step = Decimal(step_str).normalize()
    q = Decimal(str(val)).quantize(step, rounding=ROUND_DOWN)
    return format(q, "f")


def min_tradable_weight_for_instrument(
    inst: InstrumentMeta,
    mid_price: float,
    nav_usd: float,
    safety_buffer: float = 1.01,
) -> Optional[float]:
    """Return minimum portfolio weight whose rounded-down lot clears min_order_qty & min_notional_usd."""
    if not (
        math.isfinite(mid_price)
        and mid_price > 0.0
        and math.isfinite(nav_usd)
        and nav_usd > 0.0
    ):
        return None
    step = Decimal(inst.qty_step)
    if step <= 0:
        return None
    mid_dec = Decimal(str(mid_price))
    step_notional = step * mid_dec
    if step_notional <= 0:
        return None
    units_qty = (
        int((Decimal(str(inst.min_order_qty)) / step).to_integral_value(rounding=ROUND_CEILING))
        if inst.min_order_qty > 0.0
        else 1
    )
    units_notional = (
        int((Decimal(str(inst.min_notional_usd)) / step_notional).to_integral_value(rounding=ROUND_CEILING))
        if inst.min_notional_usd > 0.0
        else 1
    )
    min_units = max(1, units_qty, units_notional)
    min_notional_exact = float(Decimal(min_units) * step_notional)
    return (min_notional_exact * max(1.0001, safety_buffer)) / nav_usd


def build_rebalance_intents(
    target_weights: Mapping[str, float],
    state: RuntimeState,
    live_bbo: Mapping[str, Tuple[float, float]],
    instruments: Mapping[str, InstrumentMeta],
    bybit_map: Mapping[str, str],
    preserved_symbols: Collection[str] = (),
) -> List[OrderIntent]:
    """Convert target weights + current positions into lot-size-valid OrderIntents."""
    intents: List[OrderIntent] = []
    nav = state.equity_usd
    preserved_set = set(preserved_symbols)
    all_syms = sorted(set(target_weights.keys()) | set(state.positions.keys()))

    for sym in all_syms:
        if sym in preserved_set:
            continue
        tgt_w = float(target_weights.get(sym, 0.0))
        cur_qty = state.positions[sym].qty if sym in state.positions else 0.0
        if abs(tgt_w) <= 1e-12 and abs(cur_qty) <= 1e-12:
            continue
        inst = instruments.get(sym)
        if inst is None or inst.status != "Trading":
            raise RiskRejectionError(
                f"missing or non-trading instrument metadata for required rebalance symbol {sym}"
            )
        bbo = live_bbo.get(sym)
        if bbo is None:
            raise RiskRejectionError(
                f"missing live BBO for required rebalance symbol {sym}"
            )
        bid, ask = bbo
        if not (math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid):
            raise RiskRejectionError(
                f"invalid live BBO for required rebalance symbol {sym}: bid={bid}, ask={ask}"
            )
        mid = 0.5 * (bid + ask)
        tgt_qty = (tgt_w * nav) / mid
        raw_delta = tgt_qty - cur_qty
        if abs(raw_delta) <= 1e-12:
            continue
        side = "Buy" if raw_delta > 0.0 else "Sell"
        is_sign_flip = (cur_qty > 1e-12 and tgt_qty < -1e-12) or (cur_qty < -1e-12 and tgt_qty > 1e-12)

        if is_sign_flip:
            # Split sign-crossing flips into a pure reduce-only close leg + new-direction open leg
            # so reduce-first partial-fill gating can safely close old exposure before opening opposite risk.
            close_qty = round_qty_down(abs(cur_qty), inst.qty_step)
            if close_qty >= inst.min_order_qty:
                intents.append(
                    OrderIntent(
                        symbol=sym,
                        bybit_symbol=bybit_map.get(sym, inst.bybit_symbol),
                        side=side,
                        delta_qty=close_qty,
                        notional_usd=close_qty * mid,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=True,
                        reason="daily_rebalance",
                    )
                )
            open_qty = round_qty_down(abs(tgt_qty), inst.qty_step)
            open_notional = open_qty * mid
            if open_qty >= inst.min_order_qty and open_notional >= inst.min_notional_usd:
                intents.append(
                    OrderIntent(
                        symbol=sym,
                        bybit_symbol=bybit_map.get(sym, inst.bybit_symbol),
                        side=side,
                        delta_qty=open_qty,
                        notional_usd=open_notional,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=False,
                        reason="daily_rebalance",
                    )
                )
            continue

        abs_qty = round_qty_down(abs(raw_delta), inst.qty_step)
        if abs_qty < inst.min_order_qty:
            continue
        notional = abs_qty * mid
        reduce_only = (cur_qty > 0.0 and side == "Sell" and abs_qty <= abs(cur_qty) + 1e-12) or (
            cur_qty < 0.0 and side == "Buy" and abs_qty <= abs(cur_qty) + 1e-12
        )
        if (not reduce_only) and notional < inst.min_notional_usd:
            continue
        intents.append(
            OrderIntent(
                symbol=sym,
                bybit_symbol=bybit_map.get(sym, inst.bybit_symbol),
                side=side,
                delta_qty=abs_qty,
                notional_usd=notional,
                ref_price=mid,
                bid_price=bid,
                ask_price=ask,
                reduce_only=reduce_only,
                reason="daily_rebalance",
            )
        )
    return intents


def split_intents_to_max_order_usd(
    intents: Sequence[OrderIntent],
    instruments: Mapping[str, InstrumentMeta],
    max_order_usd: float,
    max_slippage_bps: float = 0.0,
) -> List[OrderIntent]:
    """Deterministically slice oversized intents into balanced lot-size- and min-notional-valid orders <= max_order_usd."""
    if not (math.isfinite(max_order_usd) and max_order_usd > 0.0):
        raise RiskRejectionError(f"invalid max_order_usd: {max_order_usd}")
    slip_guard = 1.0 + max(0.0, max_slippage_bps) / 1e4
    out: List[OrderIntent] = []
    for order in intents:
        if order.notional_usd * slip_guard <= max_order_usd + 1e-6:
            out.append(order)
            continue
        inst = instruments.get(order.symbol)
        if inst is None:
            raise RiskRejectionError(f"missing instrument metadata to slice oversized order {order.symbol}")
        step = Decimal(inst.qty_step)
        ref_px = max(order.ref_price, order.ask_price if order.side == "Buy" else order.bid_price) * slip_guard
        max_chunk_qty = round_qty_down((max_order_usd * 0.999999) / ref_px, inst.qty_step)
        max_units = int((Decimal(str(max_chunk_qty)) / step).to_integral_value(rounding=ROUND_DOWN))
        total_units = int((Decimal(str(order.delta_qty)) / step).to_integral_value(rounding=ROUND_DOWN))
        if max_units <= 0 or max_chunk_qty < inst.min_order_qty:
            raise RiskRejectionError(
                f"minimum lot for {order.symbol} exceeds max_order_usd ${max_order_usd:.2f}"
            )
        if total_units <= 0:
            continue

        # Balanced integer-step slicing prevents tiny sub-min_notional tail orders (e.g. 11 -> [6, 5] instead of [9, 2]).
        n_slices = max(2, (total_units + max_units - 1) // max_units)
        base_units, rem_units = divmod(total_units, n_slices)
        for i in range(n_slices):
            u = base_units + (1 if i < rem_units else 0)
            if u <= 0:
                continue
            chunk = float(Decimal(u) * step)
            chunk_notional = chunk * order.ref_price
            if chunk < inst.min_order_qty - 1e-12:
                raise RiskRejectionError(
                    f"cannot slice {order.symbol} into >= min_order_qty ({inst.min_order_qty}) within ${max_order_usd:.2f}"
                )
            if (not order.reduce_only) and chunk_notional < inst.min_notional_usd - 1e-9:
                raise RiskRejectionError(
                    f"cannot slice {order.symbol} into >= min_notional_usd (${inst.min_notional_usd:.2f}) within ${max_order_usd:.2f}"
                )
            if chunk_notional * slip_guard > max_order_usd + 1e-6:
                raise RiskRejectionError(
                    f"sliced order for {order.symbol} exceeds max_order_usd ${max_order_usd:.2f}"
                )
            out.append(
                OrderIntent(
                    symbol=order.symbol,
                    bybit_symbol=order.bybit_symbol,
                    side=order.side,
                    delta_qty=chunk,
                    notional_usd=chunk_notional,
                    ref_price=order.ref_price,
                    bid_price=order.bid_price,
                    ask_price=order.ask_price,
                    reduce_only=order.reduce_only,
                    reason=order.reason,
                )
            )
    return out


def compute_post_rebalance_weights(
    state: RuntimeState,
    intents: Sequence[OrderIntent],
    live_bbo: Mapping[str, Tuple[float, float]],
    worst_case_partial_fill: bool = False,
) -> Dict[str, float]:
    """Compute portfolio weights after applying intents to ALL existing positions.

    When worst_case_partial_fill=True (for resting LiveSmall PostOnly orders), assumes
    0% of reduce-only orders fill and 100% of risk-increasing orders fill so partial fills
    can NEVER breach gross leverage or single-coin caps.
    """
    if state.equity_usd <= 0.0:
        raise RiskRejectionError(f"non-positive equity_usd: {state.equity_usd}")
    cur_qty_by_sym: Dict[str, float] = {
        sym: pos.qty for sym, pos in state.positions.items() if abs(pos.qty) > 1e-12
    }
    all_delta: Dict[str, float] = {}
    inc_delta: Dict[str, float] = {}
    for order in intents:
        signed_dq = order.delta_qty if order.side == "Buy" else -order.delta_qty
        all_delta[order.symbol] = all_delta.get(order.symbol, 0.0) + signed_dq
        if not order.reduce_only:
            inc_delta[order.symbol] = inc_delta.get(order.symbol, 0.0) + signed_dq

    all_syms = set(cur_qty_by_sym.keys()) | set(all_delta.keys())
    weights: Dict[str, float] = {}
    for sym in all_syms:
        cur_q = cur_qty_by_sym.get(sym, 0.0)
        if worst_case_partial_fill:
            cand_all = cur_q + all_delta.get(sym, 0.0)
            cand_inc = cur_q + inc_delta.get(sym, 0.0)
            # Pick the worst-case magnitude among: untouched cur_q, only-increases filled, or all filled.
            qty = max((cur_q, cand_inc, cand_all), key=abs)
        else:
            qty = cur_q + all_delta.get(sym, 0.0)
        if abs(qty) <= 1e-12:
            continue
        bbo = live_bbo.get(sym)
        if bbo is not None and bbo[0] > 0.0 and bbo[1] > bbo[0]:
            mark = 0.5 * (bbo[0] + bbo[1])
        elif sym in state.positions and state.positions[sym].last_mark_price > 0.0:
            mark = state.positions[sym].last_mark_price
        else:
            raise RiskRejectionError(f"missing mark price for post-rebalance position {sym}")
        weights[sym] = (qty * mark) / state.equity_usd
    return weights


@dataclass(frozen=True)
class PostOnlyChasePolicy:
    """Staged PostOnly chase-to-IOC policy for LiveSmall daily rebalance orders."""

    max_post_only_attempts: int = 3
    wait_seconds: float = 5.0
    fallback_to_ioc: bool = True

    def validate(self) -> None:
        if self.max_post_only_attempts < 1:
            raise RiskRejectionError(
                f"max_post_only_attempts must be >= 1, got {self.max_post_only_attempts}"
            )
        if not (math.isfinite(self.wait_seconds) and self.wait_seconds >= 0.0):
            raise RiskRejectionError(
                f"wait_seconds must be finite and >= 0, got {self.wait_seconds}"
            )


@dataclass(frozen=True)
class FillReceipt:
    symbol: str
    bybit_symbol: str
    side: str
    qty: float  # confirmed filled qty (0.0 for resting unfilled LiveSmall PostOnly order)
    fill_price: float  # confirmed average fill price (0.0 if unfilled)
    notional_usd: float  # confirmed filled notional_usd (0.0 if unfilled)
    fee_usd: Optional[float]  # confirmed execution fee in USD; None if filled but exchange omitted fee
    reduce_only: bool
    order_id: str
    mode: str
    reason: str
    requested_qty: float = 0.0
    limit_price: float = 0.0
    order_status: str = "Filled"


def atomic_write_json(path: str, data: Mapping[str, object]) -> None:
    """Persist JSON atomically via same-directory temp file + os.replace."""
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    fd, tmp_path = tempfile.mkstemp(prefix=".tmp_state_", suffix=".json", dir=parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2, sort_keys=True)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, path)
    except Exception:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)
        raise


def append_jsonl(path: str, record: Mapping[str, object]) -> None:
    """Append one immutable audit record to an append-only JSONL ledger."""
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    line = json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n"
    with open(path, "a", encoding="utf-8") as f:
        f.write(line)
        f.flush()
        os.fsync(f.fileno())


class ShadowBroker:
    """Zero-mutation Shadow broker using live Bybit BBO + realistic VIP0 blended costs."""

    def __init__(self, one_way_cost_bps: float = 3.25) -> None:
        # 3.25 bp/side = 6.5 bp RT (75% VIP0 Maker 2bp + 25% VIP0 Taker 7bp incl. half-spread).
        self.one_way_cost_bps = one_way_cost_bps

    def mark_to_market(
        self,
        state: RuntimeState,
        live_bbo: Mapping[str, Tuple[float, float]],
        funding_rates_since_last: Optional[Mapping[str, float]] = None,
    ) -> Tuple[float, float]:
        """Update equity and position marks from live BBO and optional Bybit funding accruals."""
        price_pnl = 0.0
        fund_pnl = 0.0
        for sym, pos in list(state.positions.items()):
            if pos.qty == 0.0:
                continue
            bbo = live_bbo.get(sym)
            if bbo is not None:
                bid, ask = bbo
                if bid > 0.0 and ask > bid:
                    mid = 0.5 * (bid + ask)
                    price_pnl += pos.qty * (mid - pos.last_mark_price)
                    pos.last_mark_price = mid
            if funding_rates_since_last is not None:
                fr_val = funding_rates_since_last.get(sym)
                if fr_val is None or not math.isfinite(float(fr_val)):
                    raise RiskRejectionError(
                        f"missing or non-finite funding rate for held Shadow position {sym}"
                    )
                # Long pays +fr, short receives +fr.
                f_usd = -(pos.qty * pos.last_mark_price) * float(fr_val)
                fund_pnl += f_usd

        state.equity_usd += price_pnl + fund_pnl
        state.cumulative_funding_usd += fund_pnl
        if state.equity_usd > state.peak_equity_usd:
            state.peak_equity_usd = state.equity_usd
        if state.equity_usd > state.day_peak_equity_usd:
            state.day_peak_equity_usd = state.equity_usd
        return price_pnl, fund_pnl

    def execute_intents(
        self,
        state: RuntimeState,
        intents: Sequence[OrderIntent],
        now_utc: datetime.datetime,
        reset_day_refs: bool = False,
    ) -> List[FillReceipt]:
        """Simulate fills at realistic BBO + fee and book exact mark-to-fill slippage PnL."""
        receipts: List[FillReceipt] = []
        ts_tag = now_utc.strftime("%Y%m%dT%H%M%SZ")

        for idx, order in enumerate(intents):
            # Reduce-only emergency exits cross BBO (Taker 5.5bp); rebalances use blended 3.25bp.
            if order.reduce_only and order.reason != "daily_rebalance":
                fill_px = order.ask_price if order.side == "Buy" else order.bid_price
                fee_bps = 5.5
            else:
                fill_px = order.ref_price
                fee_bps = self.one_way_cost_bps

            notional = order.delta_qty * fill_px
            fee_usd = notional * (fee_bps / 1e4)
            signed_dq = order.delta_qty if order.side == "Buy" else -order.delta_qty

            pos = state.positions.get(order.symbol)
            ref_mark = (
                pos.last_mark_price
                if (pos is not None and pos.last_mark_price > 0.0)
                else order.ref_price
            )
            # Exact accounting identity: equity was marked at ref_mark; trading signed_dq at fill_px
            # realizes signed_dq * (ref_mark - fill_px) immediately while remaining qty stays at ref_mark.
            mark_to_fill_pnl = signed_dq * (ref_mark - fill_px)

            if pos is None:
                state.positions[order.symbol] = PositionState(
                    symbol=order.symbol,
                    bybit_symbol=order.bybit_symbol,
                    qty=signed_dq,
                    entry_price=fill_px,
                    day_ref_price=ref_mark,
                    last_mark_price=ref_mark,
                    stopped_today=False,
                )
            else:
                new_qty = pos.qty + signed_dq
                if abs(new_qty) < 1e-12:
                    pos.qty = 0.0
                    pos.last_mark_price = ref_mark
                    if order.reason.startswith("single_coin_hard_stop"):
                        pos.stopped_today = True
                else:
                    if (pos.qty >= 0.0 and new_qty > pos.qty) or (pos.qty <= 0.0 and new_qty < pos.qty):
                        pos.entry_price = (
                            abs(pos.qty) * pos.entry_price + abs(signed_dq) * fill_px
                        ) / abs(new_qty)
                    elif (pos.qty > 0.0 and new_qty < 0.0) or (pos.qty < 0.0 and new_qty > 0.0):
                        pos.entry_price = fill_px
                    pos.qty = new_qty
                    pos.last_mark_price = ref_mark

            state.equity_usd += mark_to_fill_pnl - fee_usd
            state.cumulative_fees_usd += fee_usd
            receipts.append(
                FillReceipt(
                    symbol=order.symbol,
                    bybit_symbol=order.bybit_symbol,
                    side=order.side,
                    qty=order.delta_qty,
                    fill_price=fill_px,
                    notional_usd=notional,
                    fee_usd=fee_usd,
                    reduce_only=order.reduce_only,
                    order_id=f"shadow-{ts_tag}-{idx:03d}",
                    mode=ExecutionMode.SHADOW.value,
                    reason=order.reason,
                    requested_qty=order.delta_qty,
                    limit_price=fill_px,
                    order_status="Filled",
                )
            )

        if reset_day_refs:
            state.day_peak_equity_usd = state.equity_usd
            state.halved_today = False
            state.halve_target_abs_qty = {}
            state.pending_coin_stops = []
            for pos in state.positions.values():
                pos.day_ref_price = pos.last_mark_price
                pos.stopped_today = False
            # Prune zeroed positions cleanly
            state.positions = {k: v for k, v in state.positions.items() if abs(v.qty) > 1e-12}
        return receipts


class BybitV5LiveSmallBroker:
    """Authenticated Bybit V5 Unified Trading Account adapter for gated LiveSmall mode.

    NEVER instantiated in Shadow mode. Reads API credentials only from environment variables
    (`BYBIT_API_KEY`, `BYBIT_API_SECRET`) and re-verifies RiskGuard activation before every send.
    """

    def __init__(
        self,
        risk_guard: RiskGuard,
        base_url: str = "https://api.bybit.com",
        recv_window_ms: int = 5000,
    ) -> None:
        if risk_guard.mode != ExecutionMode.LIVE_SMALL:
            raise RiskRejectionError("BybitV5LiveSmallBroker requires ExecutionMode.LIVE_SMALL")
        parsed = urllib.parse.urlparse(base_url)
        if parsed.scheme != "https" or parsed.hostname not in ALLOWED_BYBIT_HOSTS:
            raise RiskRejectionError(f"disallowed Bybit base_url: {base_url}")
        self.risk_guard = risk_guard
        self._base_url = f"https://{parsed.hostname}" + (f":{parsed.port}" if parsed.port else "")
        self.recv_window_ms = recv_window_ms
        self._verified_account_id: Optional[str] = None
        self._api_key = os.environ.get("BYBIT_API_KEY", "").strip()
        self._api_secret = os.environ.get("BYBIT_API_SECRET", "").strip()
        if not self._api_key or not self._api_secret:
            raise RiskRejectionError("missing BYBIT_API_KEY or BYBIT_API_SECRET for live_small mode")

    def _signed_request(self, method: str, path: str, body_or_query: str) -> dict:
        ts_ms = str(int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000))
        payload = f"{ts_ms}{self._api_key}{self.recv_window_ms}{body_or_query}"
        sig = hmac.new(
            self._api_secret.encode("utf-8"), payload.encode("utf-8"), hashlib.sha256
        ).hexdigest()
        headers = {
            "X-BAPI-API-KEY": self._api_key,
            "X-BAPI-SIGN": sig,
            "X-BAPI-TIMESTAMP": ts_ms,
            "X-BAPI-RECV-WINDOW": str(self.recv_window_ms),
            "Content-Type": "application/json",
            "User-Agent": "monday-xs-multi-alpha/1.0",
        }
        url = f"{self._base_url}{path}"
        if method == "GET" and body_or_query:
            url = f"{url}?{body_or_query}"
            body_bytes: Optional[bytes] = None
        else:
            body_bytes = body_or_query.encode("utf-8") if body_or_query else b""

        req = urllib.request.Request(url, data=body_bytes, headers=headers, method=method)
        with _HTTPS_OPENER.open(req, timeout=15.0) as resp:
            raw = resp.read().decode("utf-8")
            status = getattr(resp, "status", 200)
            if status < 200 or status >= 300:
                raise RuntimeError(f"Bybit V5 HTTP {status}: {raw[:200]}")
            out = json.loads(raw)
        if out.get("retCode") != 0:
            raise RuntimeError(f"Bybit V5 error {out.get('retCode')}: {out.get('retMsg')}")
        return out

    def fetch_authenticated_account_id(self) -> str:
        """Query authenticated API key identity and fail closed if userID is unavailable."""
        res = self._signed_request("GET", "/v5/user/query-api", "")
        result = res.get("result")
        if not isinstance(result, Mapping):
            raise RiskRejectionError("Bybit V5 /v5/user/query-api returned invalid result")
        raw_id = result.get("userID") or result.get("id")
        acct_id = str(raw_id).strip() if raw_id is not None else ""
        if not acct_id:
            raise RiskRejectionError("Bybit V5 /v5/user/query-api returned empty account identity")
        return acct_id

    def verify_account_identity(
        self,
        now_utc: datetime.datetime,
        nav_usd: float,
        allow_nav_above_cap_for_reduce_only: bool = False,
    ) -> str:
        """Bind live API credentials to the signed LiveSmallEnvelope account_id fail-closed."""
        acct_id = self.fetch_authenticated_account_id()
        self.risk_guard.validate_activation(
            now_utc,
            nav_usd,
            allow_nav_above_cap_for_reduce_only=allow_nav_above_cap_for_reduce_only,
            authenticated_account_id=acct_id,
        )
        self._verified_account_id = acct_id
        return acct_id

    def fetch_open_orders(self, bybit_symbol: Optional[str] = None) -> List[dict]:
        """List all active open linear USDT orders (paginated)."""
        orders: List[dict] = []
        cursor = ""
        while True:
            if bybit_symbol:
                q = f"category=linear&symbol={bybit_symbol}&openOnly=0&limit=50"
            else:
                q = "category=linear&settleCoin=USDT&openOnly=0&limit=50"
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            res = self._signed_request("GET", "/v5/order/realtime", q)
            result = res.get("result", {})
            lst = result.get("list") or []
            orders.extend(lst)
            next_cursor = str(result.get("nextPageCursor") or "")
            if not next_cursor or next_cursor == cursor:
                break
            cursor = next_cursor
        return orders

    def cancel_all_open_orders(self, bybit_symbols: Optional[Sequence[str]] = None) -> int:
        """Cancel open orders and verify zero remain on exchange read-back (fail-closed)."""
        if bybit_symbols is None:
            open_before = self.fetch_open_orders()
            if open_before:
                self._signed_request(
                    "POST",
                    "/v5/order/cancel-all",
                    json.dumps({"category": "linear", "settleCoin": "USDT"}, separators=(",", ":")),
                )
            remaining = self.fetch_open_orders()
            if remaining:
                raise RiskRejectionError(
                    f"failed to clear all open linear orders before action ({len(remaining)} remaining)"
                )
            return len(open_before)

        cancelled = 0
        for bbs in sorted(set(bybit_symbols)):
            open_before = self.fetch_open_orders(bybit_symbol=bbs)
            if open_before:
                self._signed_request(
                    "POST",
                    "/v5/order/cancel-all",
                    json.dumps({"category": "linear", "symbol": bbs}, separators=(",", ":")),
                )
                cancelled += len(open_before)
            remaining = self.fetch_open_orders(bybit_symbol=bbs)
            if remaining:
                raise RiskRejectionError(
                    f"failed to clear open orders for {bbs} ({len(remaining)} remaining)"
                )
        return cancelled

    def cancel_order(self, bybit_symbol: str, order_id: str) -> None:
        """Cancel a single resting order by orderId; tolerate 110001 (already filled/cancelled)."""
        try:
            self._signed_request(
                "POST",
                "/v5/order/cancel",
                json.dumps(
                    {"category": "linear", "symbol": bybit_symbol, "orderId": order_id},
                    separators=(",", ":"),
                ),
            )
        except RuntimeError as exc:
            if "Bybit V5 error 110001:" in str(exc):
                return
            raise

    def fetch_order_fill_status(
        self, bybit_symbol: str, order_id: str
    ) -> Tuple[str, float, float, Optional[float]]:
        """Read back execution status, cumExecQty, avgPrice, and optional cumExecFee for an orderId."""
        q = f"category=linear&symbol={bybit_symbol}&orderId={urllib.parse.quote(order_id, safe='')}"
        for endpoint in ("/v5/order/realtime", "/v5/order/history"):
            res = self._signed_request("GET", endpoint, q)
            lst = res.get("result", {}).get("list") or []
            if lst:
                item = lst[0]
                status = str(item.get("orderStatus") or "Unknown")
                exec_qty = float(item.get("cumExecQty") or 0.0)
                avg_px = float(item.get("avgPrice") or 0.0)
                fee_usd: Optional[float] = None
                raw_fee = item.get("cumExecFee")
                if raw_fee is not None and str(raw_fee).strip() != "":
                    val = float(raw_fee)
                    if math.isfinite(val):
                        fee_usd = val
                elif isinstance(item.get("cumFeeDetail"), Mapping):
                    usdt_fee = item["cumFeeDetail"].get("USDT")
                    if usdt_fee is not None and str(usdt_fee).strip() != "":
                        val = float(usdt_fee)
                        if math.isfinite(val):
                            fee_usd = val
                return status, exec_qty, avg_px, fee_usd
        return "Unknown", 0.0, 0.0, None

    def verify_one_way_mode(self, probe_bybit_symbol: str = "BTCUSDT") -> None:
        """Read-only probe proving the account uses One-Way Mode (positionIdx=0) even when flat."""
        q = f"category=linear&symbol={urllib.parse.quote(probe_bybit_symbol, safe='')}"
        res = self._signed_request("GET", "/v5/position/list", q)
        rows = res.get("result", {}).get("list") or []
        if not rows:
            raise RiskRejectionError(
                f"unable to verify Bybit One-Way Mode: empty position/list response for {probe_bybit_symbol}"
            )
        try:
            idxs = [int(item["positionIdx"]) for item in rows]
        except (KeyError, TypeError, ValueError) as exc:
            raise RiskRejectionError(
                f"malformed positionIdx in Bybit position/list response for {probe_bybit_symbol}: {exc}"
            ) from exc
        if len(rows) != 1 or idxs != [0]:
            raise RiskRejectionError(
                f"Bybit account is not in One-Way Mode on {probe_bybit_symbol} (positionIdx={idxs}); "
                "switch sub-account to One-Way Mode (positionIdx=0) before activation"
            )

    def fetch_account_equity_and_positions(
        self,
        canonical_by_bybit: Mapping[str, str],
        reject_unmanaged: bool = False,
    ) -> Tuple[float, Dict[str, PositionState]]:
        """Reconcile live UTA equity and open one-way linear perpetual positions (rejects Hedge Mode)."""
        w_res = self._signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
        equity = float(w_res["result"]["list"][0]["totalEquity"])

        positions: Dict[str, PositionState] = {}
        cursor = ""
        while True:
            q = "category=linear&settleCoin=USDT&limit=200"
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            p_res = self._signed_request("GET", "/v5/position/list", q)
            result = p_res.get("result", {})
            for item in result.get("list") or []:
                pos_idx = int(item.get("positionIdx") or 0)
                bbs = str(item["symbol"])
                if pos_idx != 0:
                    raise RiskRejectionError(
                        f"unsupported Bybit Hedge Mode (positionIdx={pos_idx}) detected on {bbs}; "
                        "switch account to One-Way mode (positionIdx=0)"
                    )
                size = float(item.get("size") or 0.0)
                if size <= 0.0:
                    continue
                if reject_unmanaged and bbs not in canonical_by_bybit:
                    raise RiskRejectionError(
                        f"unsupported non-Canon-40 open position detected on LiveSmall account: {bbs}; "
                        "use a dedicated subaccount or close unmanaged positions before rebalancing"
                    )
                canon = canonical_by_bybit.get(bbs, bbs)
                if canon in positions:
                    raise RiskRejectionError(
                        f"duplicate active position entry for {canon} ({bbs}); unsupported multi-leg position mode"
                    )
                side = str(item.get("side", ""))
                signed_qty = size if side == "Buy" else -size
                mark = float(item.get("markPrice") or item.get("avgPrice") or 0.0)
                avg = float(item.get("avgPrice") or mark)
                positions[canon] = PositionState(
                    symbol=canon,
                    bybit_symbol=bbs,
                    qty=signed_qty,
                    entry_price=avg,
                    day_ref_price=mark,
                    last_mark_price=mark,
                    stopped_today=False,
                )
            next_cursor = str(result.get("nextPageCursor") or "")
            if not next_cursor or next_cursor == cursor:
                break
            cursor = next_cursor
        return equity, positions

    def submit_orders(
        self,
        intents: Sequence[OrderIntent],
        instruments: Mapping[str, InstrumentMeta],
        now_utc: Optional[datetime.datetime],
        nav_usd: float,
        clock: Optional[Callable[[], datetime.datetime]] = None,
        audit_ledger_path: Optional[str] = None,
        chase_policy: Optional[PostOnlyChasePolicy] = None,
        bbo_fetcher: Optional[Callable[[Sequence[str]], Mapping[str, Tuple[float, float]]]] = None,
        sleep_fn: Optional[Callable[[float], None]] = None,
        pre_wave_risk_check: Optional[Callable[[Mapping[str, Tuple[float, float]]], None]] = None,
        isolate_emergency_per_symbol: bool = False,
    ) -> List[FillReceipt]:
        """Submit Post-Only Maker limit orders (rebalance, optionally with chase-to-IOC) or IOC limits (stops)."""
        def _current_utc() -> datetime.datetime:
            if clock is not None:
                return clock()
            if now_utc is not None:
                return now_utc
            return datetime.datetime.now(tz=datetime.timezone.utc)

        if chase_policy is not None:
            chase_policy.validate()

        batch_now = _current_utc()
        all_reduce_only = bool(intents) and all(o.reduce_only for o in intents)
        acct_id = self._verified_account_id or self.verify_account_identity(
            batch_now, nav_usd, allow_nav_above_cap_for_reduce_only=all_reduce_only
        )
        _, _, max_order_usd, max_slip_bps = self.risk_guard.effective_order_limits(nav_usd)
        emerg_slip_bps = self.risk_guard.effective_emergency_slippage_bps(nav_usd)
        all_emergency_reduce_only = bool(intents) and all(
            o.reduce_only and o.reason != "daily_rebalance" for o in intents
        )
        slice_slip_bps = emerg_slip_bps if all_emergency_reduce_only else max_slip_bps
        if isolate_emergency_per_symbol and all_emergency_reduce_only:
            self.risk_guard.validate_activation(
                batch_now,
                nav_usd,
                allow_nav_above_cap_for_reduce_only=True,
                authenticated_account_id=acct_id,
            )
            by_sym: Dict[str, List[OrderIntent]] = {}
            for o in intents:
                by_sym.setdefault(o.symbol, []).append(o)
            sized_intents = []
            for sym_key, sym_orders in by_sym.items():
                try:
                    sym_sized = split_intents_to_max_order_usd(
                        sym_orders, instruments, max_order_usd, max_slippage_bps=slice_slip_bps
                    )
                    self.risk_guard.validate_orders_for_submission(
                        intents=sym_sized,
                        nav_usd=nav_usd,
                        now_utc=batch_now,
                        authenticated_account_id=acct_id,
                    )
                    sized_intents.extend(sym_sized)
                except RiskRejectionError as exc:
                    # Re-verify activation so expired envelope or auth errors NEVER get swallowed.
                    self.risk_guard.validate_activation(
                        _current_utc(),
                        nav_usd,
                        allow_nav_above_cap_for_reduce_only=True,
                        authenticated_account_id=acct_id,
                    )
                    if audit_ledger_path is not None:
                        append_jsonl(
                            audit_ledger_path,
                            {
                                "event": "live_emergency_exit_deferred_gate",
                                "timestamp_utc": _current_utc().isoformat(),
                                "account_id": acct_id,
                                "symbol": sym_key,
                                "reason": sym_orders[0].reason,
                                "error": str(exc),
                            },
                        )
        else:
            sized_intents = split_intents_to_max_order_usd(
                intents, instruments, max_order_usd, max_slippage_bps=slice_slip_bps
            )
            self.risk_guard.validate_orders_for_submission(
                intents=sized_intents,
                nav_usd=nav_usd,
                now_utc=batch_now,
                authenticated_account_id=acct_id,
            )

        accepted_order_ids: List[str] = []

        def _place_and_readback(
            order: OrderIntent,
            inst: InstrumentMeta,
            qty_val: float,
            px_used: float,
            tif: str,
            chase_stage: Optional[str] = None,
        ) -> FillReceipt:
            order_now = _current_utc()
            self.risk_guard.validate_activation(
                order_now,
                nav_usd,
                allow_nav_above_cap_for_reduce_only=order.reduce_only,
                authenticated_account_id=acct_id,
            )
            qty_str = format_decimal_clean(qty_val, inst.qty_step)
            req_qty = float(qty_str)
            if Decimal(qty_str) <= 0:
                raise RiskRejectionError(f"non-positive quantized qty for {order.symbol}: {qty_val}")
            if req_qty * px_used > max_order_usd + 1e-6:
                raise RiskRejectionError(
                    f"order notional ${req_qty * px_used:.2f} for {order.symbol} exceeds max_order_usd ${max_order_usd:.2f}"
                )
            body: Dict[str, object] = {
                "category": "linear",
                "symbol": order.bybit_symbol,
                "side": order.side,
                "qty": qty_str,
                "orderType": "Limit",
                "price": format_decimal_clean(px_used, inst.tick_size),
                "timeInForce": tif,
                "positionIdx": 0,
                "reduceOnly": bool(order.reduce_only),
            }
            stage_meta: Dict[str, object] = {}
            if chase_stage is not None:
                stage_meta["chase_stage"] = chase_stage
            try:
                res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
            except Exception as exc:
                if audit_ledger_path is not None:
                    append_jsonl(
                        audit_ledger_path,
                        {
                            "event": "live_order_submit_error",
                            "timestamp_utc": _current_utc().isoformat(),
                            "account_id": acct_id,
                            "symbol": order.symbol,
                            "bybit_symbol": order.bybit_symbol,
                            "side": order.side,
                            "requested_qty": req_qty,
                            "limit_price": px_used,
                            "time_in_force": tif,
                            "reduce_only": bool(order.reduce_only),
                            "reason": order.reason,
                            "prior_accepted_order_ids": list(accepted_order_ids),
                            "error": str(exc),
                            **stage_meta,
                        },
                    )
                raise

            oid = str(res["result"].get("orderId", ""))
            accepted_order_ids.append(oid)
            if audit_ledger_path is not None:
                append_jsonl(
                    audit_ledger_path,
                    {
                        "event": "live_order_accepted",
                        "timestamp_utc": _current_utc().isoformat(),
                        "account_id": acct_id,
                        "order_id": oid,
                        "symbol": order.symbol,
                        "bybit_symbol": order.bybit_symbol,
                        "side": order.side,
                        "requested_qty": req_qty,
                        "limit_price": px_used,
                        "time_in_force": tif,
                        "reduce_only": bool(order.reduce_only),
                        "reason": order.reason,
                        **stage_meta,
                    },
                )

            order_status = "Submitted"
            confirmed_qty = 0.0
            confirmed_px = 0.0
            confirmed_fee: Optional[float] = 0.0
            if oid:
                try:
                    order_status, confirmed_qty, avg_px, raw_fee = self.fetch_order_fill_status(
                        order.bybit_symbol, oid
                    )
                except Exception as exc:
                    if audit_ledger_path is not None:
                        append_jsonl(
                            audit_ledger_path,
                            {
                                "event": "live_order_readback_error",
                                "timestamp_utc": _current_utc().isoformat(),
                                "account_id": acct_id,
                                "order_id": oid,
                                "symbol": order.symbol,
                                "bybit_symbol": order.bybit_symbol,
                                "side": order.side,
                                "requested_qty": req_qty,
                                "reduce_only": bool(order.reduce_only),
                                "reason": order.reason,
                                "error": str(exc),
                                **stage_meta,
                            },
                        )
                    raise
                if confirmed_qty > 0.0:
                    confirmed_px = avg_px if avg_px > 0.0 else px_used
                    confirmed_fee = raw_fee
                else:
                    confirmed_fee = raw_fee if raw_fee is not None else 0.0

            rec = FillReceipt(
                symbol=order.symbol,
                bybit_symbol=order.bybit_symbol,
                side=order.side,
                qty=confirmed_qty,
                fill_price=confirmed_px,
                notional_usd=confirmed_qty * confirmed_px,
                fee_usd=confirmed_fee,
                reduce_only=order.reduce_only,
                order_id=oid,
                mode=ExecutionMode.LIVE_SMALL.value,
                reason=order.reason,
                requested_qty=req_qty,
                limit_price=px_used,
                order_status=order_status,
            )
            if audit_ledger_path is not None:
                append_jsonl(
                    audit_ledger_path,
                    {
                        "event": "live_order_readback",
                        "timestamp_utc": _current_utc().isoformat(),
                        "account_id": acct_id,
                        "order_id": oid,
                        "symbol": order.symbol,
                        "bybit_symbol": order.bybit_symbol,
                        "side": order.side,
                        "requested_qty": req_qty,
                        "confirmed_qty": confirmed_qty,
                        "fill_price": confirmed_px,
                        "notional_usd": confirmed_qty * confirmed_px,
                        "fee_usd": confirmed_fee,
                        "limit_price": px_used,
                        "order_status": order_status,
                        "reduce_only": bool(order.reduce_only),
                        "reason": order.reason,
                        **stage_meta,
                    },
                )
            return rec

        def _ioc_price(
            side: str,
            ref_mid: float,
            inst: InstrumentMeta,
            slip_bps: Optional[float] = None,
        ) -> float:
            eff_bps = max_slip_bps if slip_bps is None else slip_bps
            slip_mult = eff_bps / 1e4
            if side == "Buy":
                return round_price_to_tick(ref_mid * (1.0 + slip_mult), inst.tick_size, "Buy")
            return round_price_to_tick(ref_mid * (1.0 - slip_mult), inst.tick_size, "Sell")

        def _validate_fresh_bbo(sym: str, bbo: Optional[Tuple[float, float]]) -> Tuple[float, float, float]:
            if bbo is None:
                raise RiskRejectionError(f"missing fresh BBO during PostOnly chase for {sym}")
            bid, ask = bbo
            if not (math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid):
                raise RiskRejectionError(f"invalid fresh BBO during PostOnly chase for {sym}: bid={bid}, ask={ask}")
            mid = 0.5 * (bid + ask)
            spread_bps = ((ask - bid) / mid) * 1e4
            if spread_bps > max_slip_bps + 1e-9:
                raise RiskRejectionError(
                    f"fresh spread {spread_bps:.2f}bp for {sym} exceeds max_slippage_bps {max_slip_bps:.2f}bp during chase"
                )
            return bid, ask, mid

        if chase_policy is None:
            receipts: List[FillReceipt] = []
            for order in sized_intents:
                inst = instruments[order.symbol]
                qty_str = format_decimal_clean(order.delta_qty, inst.qty_step)
                if Decimal(qty_str) <= 0:
                    continue
                is_emergency = order.reduce_only and order.reason != "daily_rebalance"
                if is_emergency:
                    px_used = _ioc_price(order.side, order.ref_price, inst, slip_bps=emerg_slip_bps)
                    tif = "IOC"
                else:
                    raw_px = order.bid_price if order.side == "Buy" else order.ask_price
                    px_used = round_price_to_tick(raw_px, inst.tick_size, order.side)
                    tif = "PostOnly"
                receipts.append(_place_and_readback(order, inst, float(qty_str), px_used, tif))
            return receipts

        # Staged wave-based PostOnly chase-to-IOC for daily rebalance orders.
        waiter = sleep_fn if sleep_fn is not None else time.sleep
        resting_statuses = frozenset({"New", "PartiallyFilled", "Untriggered"})
        terminal_statuses = frozenset({"Filled", "Cancelled", "Rejected", "Deactivated"})

        @dataclass
        class _ChaseTrack:
            order: OrderIntent
            inst: InstrumentMeta
            target_qty: float
            chaseable: bool
            last_ref_mid: float = 0.0
            filled_qty: float = 0.0
            filled_notional: float = 0.0
            filled_fee: Optional[float] = 0.0
            last_order_id: str = ""
            last_limit_price: float = 0.0
            last_status: str = "Submitted"
            active_order_id: Optional[str] = None
            active_order_accounted_qty: float = 0.0
            active_order_accounted_notional: float = 0.0
            active_order_accounted_fee: float = 0.0
            active_order_limit_px: float = 0.0
            cancel_unconfirmed: bool = False

            def remaining_qty(self) -> float:
                return round_qty_down(max(0.0, self.target_qty - self.filled_qty), self.inst.qty_step)

            def apply_readback(
                self, status: str, cum_qty: float, avg_px: float, raw_fee: Optional[float], fallback_px: float
            ) -> None:
                self.last_status = status
                if cum_qty > self.active_order_accounted_qty + 1e-12:
                    delta_q = cum_qty - self.active_order_accounted_qty
                    eff_px = avg_px if avg_px > 0.0 else fallback_px
                    target_notional = cum_qty * eff_px
                    delta_notional = max(0.0, target_notional - self.active_order_accounted_notional)
                    self.filled_qty += delta_q
                    self.filled_notional += delta_notional
                    self.active_order_accounted_qty = cum_qty
                    self.active_order_accounted_notional = target_notional
                    if raw_fee is None:
                        self.filled_fee = None
                    elif self.filled_fee is not None:
                        delta_fee = raw_fee - self.active_order_accounted_fee
                        self.filled_fee += delta_fee
                        self.active_order_accounted_fee = raw_fee

            def is_satisfied(self, ref_mid: float) -> bool:
                rem = self.remaining_qty()
                if rem < self.inst.min_order_qty - 1e-12:
                    return True
                if (not self.order.reduce_only) and self.filled_qty > 0.0 and (rem * ref_mid) < self.inst.min_notional_usd:
                    return True
                return False

            def start_new_leg(self, rec: FillReceipt) -> None:
                self.last_order_id = rec.order_id
                self.last_limit_price = rec.limit_price
                self.active_order_id = rec.order_id if (rec.order_id and rec.order_status in resting_statuses) else None
                self.active_order_accounted_qty = 0.0
                self.active_order_accounted_notional = 0.0
                self.active_order_accounted_fee = 0.0
                self.active_order_limit_px = rec.limit_price
                self.apply_readback(rec.order_status, rec.qty, rec.fill_price, rec.fee_usd, rec.limit_price)

        tracks: List[_ChaseTrack] = []
        # Wave 1: initial order placement for every intent.
        for order in sized_intents:
            inst = instruments[order.symbol]
            qty_str = format_decimal_clean(order.delta_qty, inst.qty_step)
            if Decimal(qty_str) <= 0:
                continue
            target_qty = float(qty_str)
            is_emergency = order.reduce_only and order.reason != "daily_rebalance"
            if is_emergency:
                px_used = _ioc_price(order.side, order.ref_price, inst, slip_bps=emerg_slip_bps)
                rec = _place_and_readback(order, inst, target_qty, px_used, "IOC")
            else:
                raw_px = order.bid_price if order.side == "Buy" else order.ask_price
                px_used = round_price_to_tick(raw_px, inst.tick_size, order.side)
                rec = _place_and_readback(order, inst, target_qty, px_used, "PostOnly", chase_stage="post_only_attempt_1")
            tr = _ChaseTrack(
                order=order,
                inst=inst,
                target_qty=target_qty,
                chaseable=not is_emergency,
                last_ref_mid=order.ref_price,
            )
            tr.start_new_leg(rec)
            tracks.append(tr)

        def _settle_and_cancel_resting(stage_label: str) -> None:
            resting = [
                tr
                for tr in tracks
                if tr.chaseable and tr.active_order_id is not None and not tr.cancel_unconfirmed
            ]
            if not resting:
                return
            if chase_policy.wait_seconds > 0.0:
                waiter(chase_policy.wait_seconds)
            for tr in resting:
                oid = tr.active_order_id
                if not oid:
                    continue
                st, cq, ap, rf = self.fetch_order_fill_status(tr.order.bybit_symbol, oid)
                tr.apply_readback(st, cq, ap, rf, tr.active_order_limit_px)
                if st in terminal_statuses:
                    tr.active_order_id = None
                    continue
                # Must confirm explicit terminal status after cancel before placing any replacement order!
                self.cancel_order(tr.order.bybit_symbol, oid)
                st2, cq2, ap2, rf2 = st, cq, ap, rf
                confirmed_terminal = False
                for poll_idx in range(3):
                    if poll_idx > 0 and chase_policy.wait_seconds > 0.0:
                        waiter(min(0.5, chase_policy.wait_seconds))
                    st2, cq2, ap2, rf2 = self.fetch_order_fill_status(tr.order.bybit_symbol, oid)
                    tr.apply_readback(st2, cq2, ap2, rf2, tr.active_order_limit_px)
                    if st2 in terminal_statuses:
                        confirmed_terminal = True
                        break
                if confirmed_terminal:
                    tr.active_order_id = None
                    if audit_ledger_path is not None:
                        append_jsonl(
                            audit_ledger_path,
                            {
                                "event": "live_order_chase_cancelled",
                                "timestamp_utc": _current_utc().isoformat(),
                                "account_id": acct_id,
                                "order_id": oid,
                                "symbol": tr.order.symbol,
                                "bybit_symbol": tr.order.bybit_symbol,
                                "chase_stage": stage_label,
                                "order_status_after_cancel": st2,
                                "confirmed_qty_on_leg": cq2,
                                "total_filled_qty": tr.filled_qty,
                            },
                        )
                else:
                    # Keep active_order_id tracked and refuse to submit a replacement order (no double-order!).
                    tr.cancel_unconfirmed = True
                    tr.last_status = "CancelUnconfirmed"
                    if audit_ledger_path is not None:
                        append_jsonl(
                            audit_ledger_path,
                            {
                                "event": "live_order_chase_cancel_unconfirmed",
                                "timestamp_utc": _current_utc().isoformat(),
                                "account_id": acct_id,
                                "order_id": oid,
                                "symbol": tr.order.symbol,
                                "bybit_symbol": tr.order.bybit_symbol,
                                "chase_stage": stage_label,
                                "observed_status": st2,
                                "confirmed_qty_on_leg": cq2,
                                "total_filled_qty": tr.filled_qty,
                            },
                        )

        def _fetch_bbo_map(need_tracks: Sequence[_ChaseTrack]) -> Mapping[str, Tuple[float, float]]:
            syms = sorted({tr.order.symbol for tr in need_tracks})
            if bbo_fetcher is not None:
                return bbo_fetcher(syms)
            return {tr.order.symbol: (tr.order.bid_price, tr.order.ask_price) for tr in need_tracks}

        def _eligible_for_next_wave() -> List[_ChaseTrack]:
            return [
                tr
                for tr in tracks
                if tr.chaseable
                and not tr.cancel_unconfirmed
                and tr.active_order_id is None
                and not tr.is_satisfied(tr.last_ref_mid)
            ]

        # Waves 2..max_post_only_attempts: cancel resting, refresh BBO, re-quote PostOnly.
        for attempt_idx in range(2, chase_policy.max_post_only_attempts + 1):
            _settle_and_cancel_resting(f"before_post_only_attempt_{attempt_idx}")
            pending = _eligible_for_next_wave()
            if not pending:
                break
            fresh_bbo = _fetch_bbo_map(pending)
            if pre_wave_risk_check is not None:
                pre_wave_risk_check(fresh_bbo)
            for tr in pending:
                bid, ask, mid = _validate_fresh_bbo(tr.order.symbol, fresh_bbo.get(tr.order.symbol))
                tr.last_ref_mid = mid
                if tr.is_satisfied(mid):
                    continue
                rem_qty = tr.remaining_qty()
                raw_px = bid if tr.order.side == "Buy" else ask
                px_used = round_price_to_tick(raw_px, tr.inst.tick_size, tr.order.side)
                rec = _place_and_readback(
                    tr.order, tr.inst, rem_qty, px_used, "PostOnly", chase_stage=f"post_only_attempt_{attempt_idx}"
                )
                tr.start_new_leg(rec)

        # Final wave: optional slippage-capped IOC fallback for any remaining unfilled qty.
        if chase_policy.fallback_to_ioc:
            _settle_and_cancel_resting("before_ioc_fallback")
            pending_ioc = _eligible_for_next_wave()
            if pending_ioc:
                fresh_bbo = _fetch_bbo_map(pending_ioc)
                if pre_wave_risk_check is not None:
                    pre_wave_risk_check(fresh_bbo)
                for tr in pending_ioc:
                    _, _, mid = _validate_fresh_bbo(tr.order.symbol, fresh_bbo.get(tr.order.symbol))
                    tr.last_ref_mid = mid
                    if tr.is_satisfied(mid):
                        continue
                    rem_qty = tr.remaining_qty()
                    px_used = _ioc_price(tr.order.side, mid, tr.inst)
                    rec = _place_and_readback(
                        tr.order, tr.inst, rem_qty, px_used, "IOC", chase_stage="ioc_fallback"
                    )
                    tr.start_new_leg(rec)

        consolidated: List[FillReceipt] = []
        for tr in tracks:
            avg_fill_px = (tr.filled_notional / tr.filled_qty) if tr.filled_qty > 0.0 else 0.0
            if tr.cancel_unconfirmed:
                final_status = "CancelUnconfirmed"
            elif tr.is_satisfied(tr.last_ref_mid) and tr.filled_qty > 0.0:
                final_status = "Filled"
            else:
                final_status = tr.last_status
            consolidated.append(
                FillReceipt(
                    symbol=tr.order.symbol,
                    bybit_symbol=tr.order.bybit_symbol,
                    side=tr.order.side,
                    qty=tr.filled_qty,
                    fill_price=avg_fill_px,
                    notional_usd=tr.filled_notional,
                    fee_usd=tr.filled_fee,
                    reduce_only=tr.order.reduce_only,
                    order_id=tr.last_order_id,
                    mode=ExecutionMode.LIVE_SMALL.value,
                    reason=tr.order.reason,
                    requested_qty=tr.target_qty,
                    limit_price=tr.last_limit_price,
                    order_status=final_status,
                )
            )
        return consolidated
