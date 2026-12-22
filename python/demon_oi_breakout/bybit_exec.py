"""Execution adapters for Engine 3A: ShadowBroker (default) and gated BybitV5LiveSmallBroker."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
import ssl
import tempfile
import urllib.parse
import urllib.request
from dataclasses import dataclass
from decimal import Decimal, ROUND_DOWN, ROUND_UP
from typing import Dict, Mapping, Optional, Tuple

from .market_data import InstrumentMeta
from .risk import (
    EntryOrderIntent,
    ExecutionMode,
    OpenPosition,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from .spec import DemonBreakoutParams

ALLOWED_BYBIT_HOSTS = frozenset({"api.bybit.com", "api-testnet.bybit.com"})
_TLS_CONTEXT = ssl.create_default_context()


def _build_https_only_opener() -> urllib.request.OpenerDirector:
    opener = urllib.request.OpenerDirector()
    opener.add_handler(urllib.request.HTTPSHandler(context=_TLS_CONTEXT))
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    return opener


_HTTPS_OPENER = _build_https_only_opener()


def round_qty_down(qty: float, qty_step: str) -> float:
    if qty <= 0.0:
        return 0.0
    step = Decimal(qty_step)
    q_dec = Decimal(str(qty))
    units = (q_dec / step).to_integral_value(rounding=ROUND_DOWN)
    return float(units * step)


def format_decimal_clean(val: float, step_str: str) -> str:
    step = Decimal(step_str).normalize()
    q = Decimal(str(val)).quantize(step, rounding=ROUND_DOWN)
    return format(q, "f")


def format_decimal_up(val: float, step_str: str) -> str:
    step = Decimal(step_str).normalize()
    q = Decimal(str(val)).quantize(step, rounding=ROUND_UP)
    return format(q, "f")


def atomic_write_json(path: str, data: Mapping[str, object]) -> None:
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
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    line = json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n"
    with open(path, "a", encoding="utf-8") as f:
        f.write(line)
        f.flush()
        os.fsync(f.fileno())


@dataclass(frozen=True)
class TradeReceipt:
    symbol: str
    side: str
    qty: float  # confirmed filled qty
    fill_price: float  # confirmed average fill price
    notional_usd: float  # confirmed filled notional
    fee_usd: Optional[float]
    realized_pnl_usd: Optional[float]
    reason: str
    order_id: str
    mode: str
    requested_qty: float = 0.0
    limit_price: float = 0.0
    order_status: str = "Filled"


class ShadowBroker:
    """Zero-mutation Shadow broker with conservative 60bp RT stress pricing (15bp slip + 5.5bp taker/side)."""

    def __init__(self, one_way_slip_bps: float = 15.0, taker_fee_bps: float = 5.5) -> None:
        self.one_way_slip_bps = one_way_slip_bps
        self.taker_fee_bps = taker_fee_bps

    def mark_to_market(
        self,
        state: RuntimeState,
        live_bbo: Mapping[str, Tuple[float, float]],
        funding_by_symbol: Optional[Mapping[str, float]] = None,
        now_ms: Optional[int] = None,
    ) -> Tuple[float, float]:
        price_pnl = 0.0
        fund_pnl = 0.0
        for sym, pos in state.positions.items():
            bbo = live_bbo.get(sym)
            if bbo is not None:
                bid, ask = bbo
                if bid > 0.0 and ask > bid:
                    mid = 0.5 * (bid + ask)
                    price_pnl += pos.qty * (mid - pos.last_mark_price)
                    pos.last_mark_price = mid
                    if mid > pos.peak_price:
                        pos.peak_price = mid
            if funding_by_symbol is not None and sym in funding_by_symbol:
                fr = float(funding_by_symbol[sym])
                if not math.isfinite(fr):
                    raise RiskRejectionError(f"non-finite funding rate for {sym}")
                f_usd = -(pos.qty * pos.last_mark_price) * fr
                fund_pnl += f_usd
                pos.cumulative_funding_usd += f_usd
                if now_ms is not None:
                    pos.last_funding_settled_ms = now_ms

        state.equity_usd += price_pnl + fund_pnl
        state.cumulative_funding_usd += fund_pnl
        if state.equity_usd > state.peak_equity_usd:
            state.peak_equity_usd = state.equity_usd
        return price_pnl, fund_pnl

    def open_long(
        self,
        state: RuntimeState,
        intent: EntryOrderIntent,
        now_utc: datetime.datetime,
        params: DemonBreakoutParams,
        seq_idx: int = 0,
    ) -> TradeReceipt:
        now_ms = int(now_utc.timestamp() * 1000)
        fill_px = intent.ask_price * (1.0 + self.one_way_slip_bps / 1e4)
        notional = intent.qty * fill_px
        fee_usd = notional * (self.taker_fee_bps / 1e4)
        mid = 0.5 * (intent.bid_price + intent.ask_price)
        # Equity immediately realizes entry half-spread + slippage + fee (marking position at live mid).
        entry_slip_pnl = intent.qty * (mid - fill_px)
        state.equity_usd += entry_slip_pnl - fee_usd
        state.cumulative_fees_usd += fee_usd

        sl_px = fill_px * (1.0 - params.hard_sl_pct)
        deadline_ms = now_ms + params.max_hold_hours * 3_600_000
        next_full_hour_ms = ((now_ms // 3_600_000) + 1) * 3_600_000
        state.positions[intent.symbol] = OpenPosition(
            symbol=intent.symbol,
            bybit_symbol=intent.bybit_symbol,
            qty=intent.qty,
            entry_price=fill_px,
            peak_price=max(fill_px, mid),
            sl_price=sl_px,
            last_mark_price=mid,
            opened_at_ms=now_ms,
            deadline_ms=deadline_ms,
            last_peak_check_ms=next_full_hour_ms,
            last_funding_settled_ms=now_ms,
            entry_oi_chg_7d=intent.oi_chg_7d_coin,
            entry_prem_24h_bps=intent.prem_24h_bps,
            entry_fee_usd=fee_usd,
            cumulative_funding_usd=0.0,
        )
        ts_tag = now_utc.strftime("%Y%m%dT%H%M%SZ")
        return TradeReceipt(
            symbol=intent.symbol,
            side="Buy",
            qty=intent.qty,
            fill_price=fill_px,
            notional_usd=notional,
            fee_usd=fee_usd,
            realized_pnl_usd=None,
            reason="demon_oi_breakout_entry",
            order_id=f"shadow-e3a-open-{ts_tag}-{seq_idx:02d}",
            mode=ExecutionMode.SHADOW.value,
            requested_qty=intent.qty,
            limit_price=fill_px,
            order_status="Filled",
        )

    def close_long(
        self,
        state: RuntimeState,
        symbol: str,
        bid_price: float,
        trigger_price: float,
        reason: str,
        now_utc: datetime.datetime,
        params: DemonBreakoutParams,
        seq_idx: int = 0,
    ) -> TradeReceipt:
        pos = state.positions.pop(symbol)
        now_ms = int(now_utc.timestamp() * 1000)
        base_exit_px = min(bid_price, trigger_price) if trigger_price > 0.0 else bid_price
        exit_px = base_exit_px * (1.0 - self.one_way_slip_bps / 1e4)
        notional = pos.qty * exit_px
        fee_usd = notional * (self.taker_fee_bps / 1e4)
        mark_to_exit_pnl = pos.qty * (exit_px - pos.last_mark_price)

        state.equity_usd += mark_to_exit_pnl - fee_usd
        state.cumulative_fees_usd += fee_usd
        if state.equity_usd > state.peak_equity_usd:
            state.peak_equity_usd = state.equity_usd

        trade_net_pnl = (
            pos.qty * (exit_px - pos.entry_price)
            - pos.entry_fee_usd
            - fee_usd
            + pos.cumulative_funding_usd
        )
        state.total_trades += 1
        if trade_net_pnl > 0.0:
            state.win_trades += 1
        if reason == "hard_sl_10pct":
            state.sl_hits += 1
        elif reason == "trailing_stop_20pct":
            state.trail_hits += 1
        elif reason == "max_hold_168h":
            state.ttl_hits += 1
        state.cumulative_realized_pnl_usd += trade_net_pnl
        state.symbol_cooldown_until_ms[symbol] = now_ms + params.symbol_cooldown_hours * 3_600_000

        ts_tag = now_utc.strftime("%Y%m%dT%H%M%SZ")
        return TradeReceipt(
            symbol=symbol,
            side="Sell",
            qty=pos.qty,
            fill_price=exit_px,
            notional_usd=notional,
            fee_usd=fee_usd,
            realized_pnl_usd=round(trade_net_pnl, 4),
            reason=reason,
            order_id=f"shadow-e3a-close-{ts_tag}-{seq_idx:02d}",
            mode=ExecutionMode.SHADOW.value,
            requested_qty=pos.qty,
            limit_price=exit_px,
            order_status="Filled",
        )


class BybitV5LiveSmallBroker:
    """Authenticated Bybit V5 Unified Trading Account adapter for gated LiveSmall Engine 3A."""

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
            "User-Agent": "monday-demon-oi-breakout/1.0",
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

    def verify_account_identity(
        self,
        now_utc: datetime.datetime,
        nav_usd: float,
        allow_nav_above_cap_for_reduce_only: bool = False,
    ) -> str:
        res = self._signed_request("GET", "/v5/user/query-api", "")
        result = res.get("result")
        if not isinstance(result, Mapping):
            raise RiskRejectionError("Bybit V5 /v5/user/query-api returned invalid result")
        acct_id = str(result.get("userID") or result.get("id") or "").strip()
        if not acct_id:
            raise RiskRejectionError("Bybit V5 /v5/user/query-api returned empty account identity")
        self.risk_guard.validate_activation(
            now_utc,
            nav_usd,
            allow_nav_above_cap_for_reduce_only=allow_nav_above_cap_for_reduce_only,
            authenticated_account_id=acct_id,
        )
        self._verified_account_id = acct_id
        return acct_id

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

    def fetch_open_orders(self, bybit_symbol: Optional[str] = None) -> list[dict]:
        """List all active open linear USDT orders (paginated, strictly read-only)."""
        orders: list[dict] = []
        cursor = ""
        while True:
            if bybit_symbol:
                q = f"category=linear&symbol={urllib.parse.quote(bybit_symbol, safe='')}&openOnly=0&limit=50"
            else:
                q = "category=linear&settleCoin=USDT&openOnly=0&limit=50"
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            res = self._signed_request("GET", "/v5/order/realtime", q)
            result = res.get("result", {})
            orders.extend(result.get("list") or [])
            next_cursor = str(result.get("nextPageCursor") or "")
            if not next_cursor or next_cursor == cursor:
                break
            cursor = next_cursor
        return orders

    def fetch_equity_and_positions(self) -> Tuple[float, Dict[str, Tuple[float, float, float]]]:
        """Return (total_equity_usd, {symbol: (signed_qty, avg_entry_px, mark_px)})."""
        w_res = self._signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
        equity = float(w_res["result"]["list"][0]["totalEquity"])
        positions: Dict[str, Tuple[float, float, float]] = {}
        cursor = ""
        while True:
            q = "category=linear&settleCoin=USDT&limit=200"
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            p_res = self._signed_request("GET", "/v5/position/list", q)
            res = p_res.get("result", {})
            for item in res.get("list") or []:
                pos_idx = int(item.get("positionIdx") or 0)
                if pos_idx != 0:
                    raise RiskRejectionError(f"unsupported Hedge Mode positionIdx={pos_idx}")
                size = float(item.get("size") or 0.0)
                if size <= 0.0:
                    continue
                sym = str(item["symbol"])
                side = str(item.get("side", ""))
                signed_qty = size if side == "Buy" else -size
                mark = float(item.get("markPrice") or item.get("avgPrice") or 0.0)
                avg = float(item.get("avgPrice") or mark)
                positions[sym] = (signed_qty, avg, mark)
            next_cursor = str(res.get("nextPageCursor") or "")
            if not next_cursor or next_cursor == cursor:
                break
            cursor = next_cursor
        return equity, positions

    def fetch_order_fill_status(
        self, bybit_symbol: str, order_id: str
    ) -> Tuple[str, float, float, Optional[float]]:
        """Read back terminal execution status, cumExecQty, avgPrice, and optional fee from Bybit V5."""
        q = f"category=linear&symbol={urllib.parse.quote(bybit_symbol, safe='')}&orderId={urllib.parse.quote(order_id, safe='')}"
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
                return status, exec_qty, avg_px, fee_usd
        return "Unknown", 0.0, 0.0, None

    def _slice_qty_to_max_order_usd(
        self,
        symbol: str,
        qty: float,
        price_ref: float,
        inst: InstrumentMeta,
        max_order_usd: float,
    ) -> list[float]:
        """Slice order quantity into lot-size-valid chunks each <= max_order_usd."""
        if not (math.isfinite(max_order_usd) and max_order_usd > 0.0 and price_ref > 0.0):
            raise RiskRejectionError(f"invalid order sizing inputs for {symbol}")
        step = Decimal(inst.qty_step)
        total_units = int((Decimal(str(qty)) / step).to_integral_value(rounding=ROUND_DOWN))
        if total_units <= 0:
            return []
        if float(Decimal(total_units) * step) * price_ref <= max_order_usd + 1e-6:
            return [float(Decimal(total_units) * step)]
        max_chunk_qty = round_qty_down((max_order_usd * 0.999999) / price_ref, inst.qty_step)
        max_units = int((Decimal(str(max_chunk_qty)) / step).to_integral_value(rounding=ROUND_DOWN))
        if max_units <= 0 or max_chunk_qty < inst.min_order_qty:
            raise RiskRejectionError(
                f"minimum lot for {symbol} exceeds envelope max_order_usd ${max_order_usd:.2f}"
            )
        n_slices = max(2, (total_units + max_units - 1) // max_units)
        base_u, rem_u = divmod(total_units, n_slices)
        chunks: list[float] = []
        for i in range(n_slices):
            u = base_u + (1 if i < rem_u else 0)
            if u <= 0:
                continue
            cq = float(Decimal(u) * step)
            if cq < inst.min_order_qty - 1e-12:
                raise RiskRejectionError(f"sliced qty for {symbol} below min_order_qty {inst.min_order_qty}")
            if cq * price_ref > max_order_usd + 1e-6:
                raise RiskRejectionError(f"sliced notional for {symbol} exceeds max_order_usd ${max_order_usd:.2f}")
            chunks.append(cq)
        return chunks

    def submit_ioc_long_entry(
        self,
        intent: EntryOrderIntent,
        inst: InstrumentMeta,
        now_utc: datetime.datetime,
        nav_usd: float,
    ) -> TradeReceipt:
        self.risk_guard.validate_activation(
            now_utc, nav_usd, authenticated_account_id=self._verified_account_id
        )
        _, _, max_order_usd, max_slip_bps = self.risk_guard.effective_order_limits(nav_usd)
        cap_px_raw = intent.ask_price * (1.0 + max_slip_bps / 1e4)
        cap_px_str = format_decimal_clean(cap_px_raw, inst.tick_size)
        cap_px = float(cap_px_str)
        qty_str = format_decimal_clean(intent.qty, inst.qty_step)
        req_qty = float(qty_str)
        if req_qty * cap_px > max_order_usd + 1e-6:
            raise RiskRejectionError(
                f"entry submitted limit notional ${req_qty * cap_px:.2f} exceeds envelope max_order_usd ${max_order_usd:.2f}"
            )
        body = {
            "category": "linear",
            "symbol": intent.bybit_symbol,
            "side": "Buy",
            "orderType": "Limit",
            "qty": qty_str,
            "price": cap_px_str,
            "timeInForce": "IOC",
            "reduceOnly": False,
            "stopLoss": format_decimal_clean(intent.sl_price, inst.tick_size),
        }
        res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
        order_id = str(res["result"]["orderId"])
        status, exec_qty, avg_px, fee_usd = self.fetch_order_fill_status(intent.bybit_symbol, order_id)
        return TradeReceipt(
            symbol=intent.symbol,
            side="Buy",
            qty=exec_qty,
            fill_price=avg_px if exec_qty > 0.0 else 0.0,
            notional_usd=(exec_qty * avg_px) if exec_qty > 0.0 else 0.0,
            fee_usd=fee_usd,
            realized_pnl_usd=None,
            reason="demon_oi_breakout_entry",
            order_id=order_id,
            mode=ExecutionMode.LIVE_SMALL.value,
            requested_qty=req_qty,
            limit_price=cap_px,
            order_status=status,
        )

    def submit_reduce_only_exit(
        self,
        symbol: str,
        qty: float,
        bid_price: float,
        ask_price: float,
        inst: InstrumentMeta,
        reason: str,
        now_utc: datetime.datetime,
        nav_usd: float,
    ) -> list[TradeReceipt]:
        self.risk_guard.validate_activation(
            now_utc,
            nav_usd,
            allow_nav_above_cap_for_reduce_only=True,
            authenticated_account_id=self._verified_account_id,
        )
        _, _, max_order_usd, max_slip_bps = self.risk_guard.effective_order_limits(nav_usd)
        if not (bid_price > 0.0 and ask_price > bid_price):
            raise RiskRejectionError(f"invalid exit BBO for {symbol}")
        mid = 0.5 * (bid_price + ask_price)
        spread_bps = (ask_price - bid_price) / mid * 1e4
        if spread_bps > max_slip_bps:
            raise RiskRejectionError(
                f"exit spread breach for {symbol}: {spread_bps:.2f}bp > max {max_slip_bps:.2f}bp"
            )
        floor_px_raw = bid_price * (1.0 - max_slip_bps / 1e4)
        floor_px_str = format_decimal_up(floor_px_raw, inst.tick_size)
        floor_px = float(floor_px_str)
        actual_slip_bps = (bid_price - floor_px) / bid_price * 1e4
        if actual_slip_bps > max_slip_bps + 1e-6:
            raise RiskRejectionError(
                f"exit rounded limit price {floor_px_str} breaches slippage cap {max_slip_bps:.2f}bp ({actual_slip_bps:.2f}bp)"
            )
        chunks = self._slice_qty_to_max_order_usd(
            symbol=symbol,
            qty=qty,
            price_ref=max(bid_price, ask_price),
            inst=inst,
            max_order_usd=max_order_usd,
        )
        receipts: list[TradeReceipt] = []
        for chunk_qty in chunks:
            qty_str = format_decimal_clean(chunk_qty, inst.qty_step)
            req_q = float(qty_str)
            body = {
                "category": "linear",
                "symbol": symbol,
                "side": "Sell",
                "orderType": "Limit",
                "qty": qty_str,
                "price": floor_px_str,
                "timeInForce": "IOC",
                "reduceOnly": True,
            }
            res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
            order_id = str(res["result"]["orderId"])
            status, exec_qty, avg_px, fee_usd = self.fetch_order_fill_status(symbol, order_id)
            receipts.append(
                TradeReceipt(
                    symbol=symbol,
                    side="Sell",
                    qty=exec_qty,
                    fill_price=avg_px if exec_qty > 0.0 else 0.0,
                    notional_usd=(exec_qty * avg_px) if exec_qty > 0.0 else 0.0,
                    fee_usd=fee_usd,
                    realized_pnl_usd=None,
                    reason=reason,
                    order_id=order_id,
                    mode=ExecutionMode.LIVE_SMALL.value,
                    requested_qty=req_q,
                    limit_price=floor_px,
                    order_status=status,
                )
            )
        return receipts
