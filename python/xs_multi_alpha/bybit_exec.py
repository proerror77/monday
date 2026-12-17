"""Execution adapters: ShadowBroker (default) and gated BybitV5LiveSmallBroker."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import http.client
import json
import os
import ssl
import tempfile
import urllib.parse
from dataclasses import asdict, dataclass
from decimal import Decimal, ROUND_DOWN
from typing import Dict, List, Mapping, Optional, Sequence, Tuple

ALLOWED_BYBIT_HOSTS = frozenset({"api.bybit.com", "api-testnet.bybit.com"})
_TLS_CONTEXT = ssl.create_default_context()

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


def build_rebalance_intents(
    target_weights: Mapping[str, float],
    state: RuntimeState,
    live_bbo: Mapping[str, Tuple[float, float]],
    instruments: Mapping[str, InstrumentMeta],
    bybit_map: Mapping[str, str],
) -> List[OrderIntent]:
    """Convert target weights + current positions into lot-size-valid OrderIntents."""
    intents: List[OrderIntent] = []
    nav = state.equity_usd
    all_syms = sorted(set(target_weights.keys()) | set(state.positions.keys()))

    for sym in all_syms:
        bbo = live_bbo.get(sym)
        inst = instruments.get(sym)
        if bbo is None or inst is None or inst.status != "Trading":
            continue
        bid, ask = bbo
        if not (bid > 0.0 and ask > bid):
            continue
        mid = 0.5 * (bid + ask)
        tgt_w = float(target_weights.get(sym, 0.0))
        cur_qty = state.positions[sym].qty if sym in state.positions else 0.0
        tgt_qty = (tgt_w * nav) / mid
        raw_delta = tgt_qty - cur_qty
        abs_qty = round_qty_down(abs(raw_delta), inst.qty_step)
        if abs_qty < inst.min_order_qty:
            continue
        notional = abs_qty * mid
        if notional < inst.min_notional_usd:
            continue
        side = "Buy" if raw_delta > 0.0 else "Sell"
        reduce_only = (cur_qty > 0.0 and side == "Sell" and abs_qty <= abs(cur_qty) + 1e-12) or (
            cur_qty < 0.0 and side == "Buy" and abs_qty <= abs(cur_qty) + 1e-12
        )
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


@dataclass(frozen=True)
class FillReceipt:
    symbol: str
    bybit_symbol: str
    side: str
    qty: float
    fill_price: float
    notional_usd: float
    fee_usd: float
    reduce_only: bool
    order_id: str
    mode: str
    reason: str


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
            if funding_rates_since_last and sym in funding_rates_since_last:
                # Long pays +fr, short receives +fr.
                f_usd = -(pos.qty * pos.last_mark_price) * float(funding_rates_since_last[sym])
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
        """Simulate fills at realistic BBO + fee and update Shadow RuntimeState."""
        receipts: List[FillReceipt] = []
        ts_tag = now_utc.strftime("%Y%m%dT%H%M%SZ")

        for idx, order in enumerate(intents):
            # Reduce-only emergency exits cross BBO (Taker 6.5bp); rebalances use blended 3.25bp.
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
            if pos is None:
                state.positions[order.symbol] = PositionState(
                    symbol=order.symbol,
                    bybit_symbol=order.bybit_symbol,
                    qty=signed_dq,
                    entry_price=fill_px,
                    day_ref_price=fill_px,
                    last_mark_price=fill_px,
                    stopped_today=False,
                )
            else:
                new_qty = pos.qty + signed_dq
                if abs(new_qty) < 1e-12:
                    pos.qty = 0.0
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
                    pos.last_mark_price = fill_px

            state.equity_usd -= fee_usd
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
                )
            )

        if reset_day_refs:
            state.day_peak_equity_usd = state.equity_usd
            state.halved_today = False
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
        self._host = parsed.hostname
        self._port = parsed.port or 443
        self.recv_window_ms = recv_window_ms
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
        target = path
        if method == "GET" and body_or_query:
            target = f"{path}?{body_or_query}"
            body_bytes: Optional[bytes] = None
        else:
            body_bytes = body_or_query.encode("utf-8") if body_or_query else b""

        conn = http.client.HTTPSConnection(self._host, self._port, timeout=15.0, context=_TLS_CONTEXT)
        try:
            conn.request(method, target, body=body_bytes, headers=headers)
            resp = conn.getresponse()
            raw = resp.read().decode("utf-8")
            if resp.status < 200 or resp.status >= 300:
                raise RuntimeError(f"Bybit V5 HTTP {resp.status}: {raw[:200]}")
            out = json.loads(raw)
        finally:
            conn.close()
        if out.get("retCode") != 0:
            raise RuntimeError(f"Bybit V5 error {out.get('retCode')}: {out.get('retMsg')}")
        return out

    def fetch_account_equity_and_positions(
        self, canonical_by_bybit: Mapping[str, str]
    ) -> Tuple[float, Dict[str, PositionState]]:
        """Reconcile live UTA equity and open linear perpetual positions."""
        w_res = self._signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
        equity = float(w_res["result"]["list"][0]["totalEquity"])

        p_res = self._signed_request("GET", "/v5/position/list", "category=linear&settleCoin=USDT&limit=200")
        positions: Dict[str, PositionState] = {}
        for item in p_res["result"]["list"]:
            size = float(item.get("size") or 0.0)
            if size <= 0.0:
                continue
            bbs = str(item["symbol"])
            canon = canonical_by_bybit.get(bbs, bbs)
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
        return equity, positions

    def submit_orders(
        self,
        intents: Sequence[OrderIntent],
        instruments: Mapping[str, InstrumentMeta],
        now_utc: datetime.datetime,
        nav_usd: float,
    ) -> List[FillReceipt]:
        """Submit Post-Only Maker limit orders (rebalance) or Reduce-Only Market orders (stops)."""
        all_reduce_only = bool(intents) and all(o.reduce_only for o in intents)
        self.risk_guard.validate_activation(
            now_utc, nav_usd, allow_nav_above_cap_for_reduce_only=all_reduce_only
        )
        receipts: List[FillReceipt] = []
        for order in intents:
            inst = instruments[order.symbol]
            qty_str = format_decimal_clean(order.delta_qty, inst.qty_step)
            if Decimal(qty_str) <= 0:
                continue
            is_emergency = order.reduce_only and order.reason != "daily_rebalance"
            body: Dict[str, object] = {
                "category": "linear",
                "symbol": order.bybit_symbol,
                "side": order.side,
                "qty": qty_str,
                "reduceOnly": bool(order.reduce_only),
            }
            if is_emergency:
                body["orderType"] = "Market"
                body["timeInForce"] = "IOC"
                px_used = order.ask_price if order.side == "Buy" else order.bid_price
            else:
                # Post-Only resting quote at best bid (Buy) or best ask (Sell) to earn VIP0 Maker fee.
                raw_px = order.bid_price if order.side == "Buy" else order.ask_price
                lim_px = round_price_to_tick(raw_px, inst.tick_size, order.side)
                body["orderType"] = "Limit"
                body["price"] = format_decimal_clean(lim_px, inst.tick_size)
                body["timeInForce"] = "PostOnly"
                px_used = lim_px

            res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
            oid = str(res["result"].get("orderId", ""))
            receipts.append(
                FillReceipt(
                    symbol=order.symbol,
                    bybit_symbol=order.bybit_symbol,
                    side=order.side,
                    qty=float(qty_str),
                    fill_price=px_used,
                    notional_usd=float(qty_str) * px_used,
                    fee_usd=0.0,
                    reduce_only=order.reduce_only,
                    order_id=oid,
                    mode=ExecutionMode.LIVE_SMALL.value,
                    reason=order.reason,
                )
            )
        return receipts
