"""Fail-closed Bybit V5 HTTPS REST adapter for Deep Wick LiveSmall."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
import urllib.parse
import urllib.request
from decimal import Decimal, ROUND_DOWN, ROUND_UP
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

from .envelope import EnvelopeError, LiveSmallEnvelope, verify_envelope
from .spec import DeepWickSpec, StrategyProfile
from .strategy import Bar1m, InstrumentMeta, format_quantized, quantize_down, quantize_up

ALLOWED_BYBIT_REST_HOSTS = frozenset({"api.bybit.com"})
ALLOWED_BYBIT_WS_HOSTS = frozenset({"stream.bybit.com"})
BYBIT_PUBLIC_LINEAR_WS_URL = "wss://stream.bybit.com/v5/public/linear"
DEFAULT_RECV_WINDOW_MS = 10_000
BYBIT_RET_TIMESTAMP_ERR = 10002
ENTRY_LINK_PREFIX = "dw-ent-"
TP_LINK_PREFIX = "dw-tp-"
EXIT_LINK_PREFIX = "dw-ex-"


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        raise RuntimeError(f"HTTP redirect rejected fail-closed (code={code})")


_HTTPS_OPENER = urllib.request.build_opener(_NoRedirectHandler())


def _validate_rest_url(base_url: str) -> str:
    parsed = urllib.parse.urlparse(base_url)
    if parsed.scheme != "https" or parsed.hostname not in ALLOWED_BYBIT_REST_HOSTS:
        raise EnvelopeError(f"disallowed Bybit REST base_url: {base_url!r}")
    return f"https://{parsed.hostname}" + (f":{parsed.port}" if parsed.port else "")


def slice_qty_for_order_cap(
    qty: float,
    ref_price: float,
    inst: InstrumentMeta,
    max_order_usd: float,
) -> List[float]:
    """Split a quantity into reduce-only chunks each strictly <= max_order_usd (Decimal-exact)."""
    if not (math.isfinite(qty) and math.isfinite(ref_price) and ref_price > 0.0 and inst.qty_step > 0.0):
        return []
    d_step = Decimal(str(inst.qty_step))
    d_total_units = (Decimal(str(abs(qty))) / d_step).to_integral_value(rounding=ROUND_DOWN)
    if d_total_units <= 0:
        return []
    d_max_units = (Decimal(str(max_order_usd)) / (Decimal(str(ref_price)) * d_step)).to_integral_value(
        rounding=ROUND_DOWN
    )
    if d_max_units <= 0:
        raise EnvelopeError(
            f"cannot size chunk for {inst.symbol} under max_order_usd={max_order_usd:.2f} at price={ref_price}"
        )
    chunks: List[float] = []
    rem_units = d_total_units
    guard = 0
    while rem_units > 0 and guard < 1000:
        guard += 1
        ch_units = rem_units if rem_units <= d_max_units else d_max_units
        chunks.append(float(ch_units * d_step))
        rem_units -= ch_units
    return chunks


class BybitV5PublicClient:
    """Strictly read-only Bybit V5 public linear perpetual data client."""

    def __init__(self, base_url: str = "https://api.bybit.com", timeout: float = 15.0) -> None:
        self._base_url = _validate_rest_url(base_url)
        self.timeout = timeout

    def _get(self, path: str, params: Mapping[str, Any]) -> dict:
        q = urllib.parse.urlencode(sorted(params.items()))
        url = f"{self._base_url}{path}?{q}" if q else f"{self._base_url}{path}"
        req = urllib.request.Request(
            url,
            headers={"User-Agent": "monday-deep-wick-live/1.0"},
            method="GET",
        )
        with _HTTPS_OPENER.open(req, timeout=self.timeout) as resp:
            raw = resp.read().decode("utf-8")
            out = json.loads(raw)
        if out.get("retCode") != 0:
            raise RuntimeError(f"Bybit public API error {out.get('retCode')}: {out.get('retMsg')}")
        return out

    def fetch_instruments_info(self, symbols: Sequence[str]) -> Dict[str, InstrumentMeta]:
        want = set(symbols)
        found: Dict[str, InstrumentMeta] = {}
        cursor = ""
        while True:
            params: Dict[str, Any] = {"category": "linear", "limit": 1000}
            if cursor:
                params["cursor"] = cursor
            res = self._get("/v5/market/instruments-info", params)
            result = res.get("result") or {}
            for item in result.get("list") or []:
                sym = str(item.get("symbol") or "")
                if sym not in want or item.get("status") != "Trading":
                    continue
                pf = item.get("priceFilter") or {}
                lf = item.get("lotSizeFilter") or {}
                tick = float(pf.get("tickSize") or 0.0)
                step = float(lf.get("qtyStep") or 0.0)
                min_qty = float(lf.get("minOrderQty") or 0.0)
                min_not = float(lf.get("minNotionalValue") or 5.0)
                if tick > 0.0 and step > 0.0 and min_qty > 0.0:
                    found[sym] = InstrumentMeta(
                        symbol=sym,
                        tick_size=tick,
                        qty_step=step,
                        min_order_qty=min_qty,
                        min_notional_usd=max(min_not, 5.0),
                    )
            nxt = str(result.get("nextPageCursor") or "")
            if not nxt or nxt == cursor:
                break
            cursor = nxt
        return found

    def fetch_tickers(self, symbols: Sequence[str]) -> Dict[str, Tuple[float, float, float]]:
        want = set(symbols)
        res = self._get("/v5/market/tickers", {"category": "linear"})
        out: Dict[str, Tuple[float, float, float]] = {}
        for item in (res.get("result") or {}).get("list") or []:
            sym = str(item.get("symbol") or "")
            if sym not in want:
                continue
            bid = float(item.get("bid1Price") or 0.0)
            ask = float(item.get("ask1Price") or 0.0)
            last = float(item.get("lastPrice") or 0.0)
            if bid > 0.0 and ask >= bid and last > 0.0:
                out[sym] = (bid, ask, last)
        return out

    def fetch_closed_1m_klines(self, symbol: str, now_ms: int, limit: int = 95) -> List[Bar1m]:
        cur_min_ms = (now_ms // 60_000) * 60_000
        res = self._get(
            "/v5/market/kline",
            {"category": "linear", "symbol": symbol, "interval": "1", "limit": min(200, max(limit, 10))},
        )
        rows = (res.get("result") or {}).get("list") or []
        bars: List[Bar1m] = []
        for row in rows:
            ts_ms = int(row[0])
            if ts_ms >= cur_min_ms:
                continue  # Strictly exclude still-open 1m bar!
            bars.append(
                Bar1m(
                    ts_ms=ts_ms,
                    open=float(row[1]),
                    high=float(row[2]),
                    low=float(row[3]),
                    close=float(row[4]),
                )
            )
        bars.sort(key=lambda b: b.ts_ms)
        return bars


class BybitV5PrivateClient:
    """Envelope-gated Bybit V5 Unified Trading Account private execution adapter."""

    def __init__(
        self,
        *,
        envelope: LiveSmallEnvelope,
        profile: StrategyProfile,
        spec: DeepWickSpec,
        confirm_live_small: bool,
        base_url: str = "https://api.bybit.com",
        recv_window_ms: int = DEFAULT_RECV_WINDOW_MS,
        timeout: float = 15.0,
    ) -> None:
        self._base_url = _validate_rest_url(base_url)
        self.envelope = envelope
        self.profile = profile
        self.spec = spec
        self.confirm_live_small = confirm_live_small
        self.recv_window_ms = recv_window_ms
        self.timeout = timeout
        self._api_key = os.environ.get("BYBIT_API_KEY", "").strip()
        self._api_secret = os.environ.get("BYBIT_API_SECRET", "").strip()
        self._hmac_key = os.environ.get("MONDAY_ENVELOPE_HMAC_KEY", "").strip()
        if not self._api_key or not self._api_secret:
            raise EnvelopeError("missing BYBIT_API_KEY or BYBIT_API_SECRET")
        if not self._hmac_key:
            raise EnvelopeError("missing MONDAY_ENVELOPE_HMAC_KEY")
        self._verified_account_id: Optional[str] = None

    def _signed_request(self, method: str, path: str, body_or_query: str) -> dict:
        # Retry strictly on explicit Bybit V5 retCode=10002 (auth-layer timestamp/recv_window reject before
        # order routing) with freshly recomputed signature; NEVER retry on network/timeout/non-10002 errors.
        max_10002_retries = 2 if method == "GET" else 1
        url = f"{self._base_url}{path}"
        if method == "GET" and body_or_query:
            url = f"{url}?{body_or_query}"
            data: Optional[bytes] = None
        else:
            data = body_or_query.encode("utf-8") if body_or_query else b""

        for attempt in range(max_10002_retries + 1):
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
                "User-Agent": "monday-deep-wick-live/1.0",
            }
            req = urllib.request.Request(url, data=data, headers=headers, method=method)
            with _HTTPS_OPENER.open(req, timeout=self.timeout) as resp:
                raw = resp.read().decode("utf-8")
                out = json.loads(raw)
            ret_code = out.get("retCode")
            if ret_code == 0:
                return out
            if ret_code == BYBIT_RET_TIMESTAMP_ERR and attempt < max_10002_retries:
                continue
            raise RuntimeError(f"Bybit V5 private error {ret_code}: {out.get('retMsg')}")
        raise RuntimeError("Bybit V5 private request exhausted retries")

    def _require_envelope_valid(
        self,
        *,
        nav_usd: Optional[float] = None,
        reduce_only: bool = False,
        require_confirm: bool = True,
    ) -> None:
        if require_confirm and not self.confirm_live_small:
            raise EnvelopeError("live order submission requires confirm_live_small=True")
        verify_envelope(
            self.envelope,
            expected_profile=self.profile,
            hmac_secret=self._hmac_key,
            authenticated_account_id=self._verified_account_id,
            nav_usd=nav_usd,
            allow_nav_above_cap_for_reduce_only=reduce_only,
            spec=self.spec,
        )

    def fetch_authenticated_account_id(self) -> str:
        res = self._signed_request("GET", "/v5/user/query-api", "")
        result = res.get("result")
        if not isinstance(result, Mapping):
            raise EnvelopeError("Bybit /v5/user/query-api returned invalid payload")
        raw_id = result.get("userID") or result.get("id")
        acct = str(raw_id).strip() if raw_id is not None else ""
        if not acct:
            raise EnvelopeError("Bybit /v5/user/query-api returned empty userID")
        return acct

    def verify_one_way_mode(self, probe_symbol: str = "BTCUSDT") -> None:
        res = self._signed_request(
            "GET",
            "/v5/position/list",
            f"category=linear&symbol={urllib.parse.quote(probe_symbol, safe='')}",
        )
        rows = (res.get("result") or {}).get("list") or []
        if not rows:
            raise EnvelopeError(f"cannot verify One-Way Mode: empty position/list for {probe_symbol}")
        idxs = [int(r["positionIdx"]) for r in rows]
        if len(rows) != 1 or idxs != [0]:
            raise EnvelopeError(f"Bybit account is not One-Way Mode (positionIdx={idxs})")

    def fetch_wallet_equity(self) -> Tuple[float, float]:
        res = self._signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
        row = (res.get("result") or {}).get("list")[0]
        eq = float(row.get("totalEquity") or 0.0)
        avail = float(row.get("totalAvailableBalance") or 0.0)
        if not (math.isfinite(eq) and eq > 0.0):
            raise EnvelopeError(f"invalid Bybit UTA totalEquity: {eq}")
        return eq, max(0.0, avail)

    def verify_account_and_envelope(self, *, allow_nav_above_cap: bool = False) -> Tuple[str, float, float]:
        acct_id = self.fetch_authenticated_account_id()
        self._verified_account_id = acct_id
        self.verify_one_way_mode()
        eq, avail = self.fetch_wallet_equity()
        self._require_envelope_valid(
            nav_usd=eq,
            reduce_only=allow_nav_above_cap,
            require_confirm=False,
        )
        return acct_id, eq, avail

    def fetch_open_positions(self) -> Dict[str, Tuple[float, float, float]]:
        """Return {symbol: (signed_qty, avg_entry_price, mark_price)} for all open linear USDT positions."""
        positions: Dict[str, Tuple[float, float, float]] = {}
        cursor = ""
        while True:
            q = "category=linear&settleCoin=USDT&limit=200"
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            res = self._signed_request("GET", "/v5/position/list", q)
            result = res.get("result") or {}
            for row in result.get("list") or []:
                idx = int(row.get("positionIdx", 0))
                if idx != 0:
                    raise EnvelopeError(f"non-One-Way positionIdx={idx} on {row.get('symbol')}")
                size = float(row.get("size") or 0.0)
                if size <= 0.0:
                    continue
                side = str(row.get("side") or "")
                signed = size if side == "Buy" else -size
                sym = str(row.get("symbol") or "")
                avg_px = float(row.get("avgPrice") or 0.0)
                mark_px = float(row.get("markPrice") or avg_px)
                positions[sym] = (signed, avg_px, mark_px)
            nxt = str(result.get("nextPageCursor") or "")
            if not nxt or nxt == cursor:
                break
            cursor = nxt
        return positions

    def fetch_open_orders(self, symbol: Optional[str] = None) -> List[dict]:
        orders: List[dict] = []
        cursor = ""
        while True:
            q = (
                f"category=linear&symbol={urllib.parse.quote(symbol, safe='')}&openOnly=0&limit=50"
                if symbol
                else "category=linear&settleCoin=USDT&openOnly=0&limit=50"
            )
            if cursor:
                q = f"{q}&cursor={urllib.parse.quote(cursor, safe='')}"
            res = self._signed_request("GET", "/v5/order/realtime", q)
            result = res.get("result") or {}
            orders.extend(result.get("list") or [])
            nxt = str(result.get("nextPageCursor") or "")
            if not nxt or nxt == cursor:
                break
            cursor = nxt
        return orders

    def fetch_order_status(self, symbol: str, order_id: str) -> Tuple[str, float, float]:
        q = (
            f"category=linear&symbol={urllib.parse.quote(symbol, safe='')}"
            f"&orderId={urllib.parse.quote(order_id, safe='')}"
        )
        for ep in ("/v5/order/realtime", "/v5/order/history"):
            res = self._signed_request("GET", ep, q)
            lst = (res.get("result") or {}).get("list") or []
            if lst:
                it = lst[0]
                return (
                    str(it.get("orderStatus") or "Unknown"),
                    float(it.get("cumExecQty") or 0.0),
                    float(it.get("avgPrice") or 0.0),
                )
        return "Unknown", 0.0, 0.0

    def fetch_order_status_by_link_id(self, symbol: str, order_link_id: str) -> Tuple[str, str, float, float]:
        """Look up order (orderId, orderStatus, cumExecQty, avgPrice) by client orderLinkId."""
        q = (
            f"category=linear&symbol={urllib.parse.quote(symbol, safe='')}"
            f"&orderLinkId={urllib.parse.quote(order_link_id, safe='')}"
        )
        for ep in ("/v5/order/realtime", "/v5/order/history"):
            res = self._signed_request("GET", ep, q)
            lst = (res.get("result") or {}).get("list") or []
            if lst:
                it = lst[0]
                return (
                    str(it.get("orderId") or ""),
                    str(it.get("orderStatus") or "Unknown"),
                    float(it.get("cumExecQty") or 0.0),
                    float(it.get("avgPrice") or 0.0),
                )
        return "", "NotFound", 0.0, 0.0

    def cancel_order(self, symbol: str, order_id: str) -> bool:
        body = json.dumps(
            {"category": "linear", "symbol": symbol, "orderId": order_id},
            separators=(",", ":"),
        )
        try:
            self._signed_request("POST", "/v5/order/cancel", body)
            return True
        except RuntimeError as exc:
            # Bybit retCodes for already-cancelled / already-filled / not-found orders.
            msg = str(exc)
            if any(code in msg for code in ("110001", "170213")):
                return False
            raise

    def cancel_all_open_orders(self, *, entry_only: bool = False) -> int:
        open_orders = self.fetch_open_orders()
        if not entry_only:
            if open_orders:
                self._signed_request(
                    "POST",
                    "/v5/order/cancel-all",
                    json.dumps({"category": "linear", "settleCoin": "USDT"}, separators=(",", ":")),
                )
            rem = self.fetch_open_orders()
            if rem:
                raise EnvelopeError(f"failed to cancel all linear open orders ({len(rem)} remaining)")
            return len(open_orders)

        cancelled = 0
        for o in open_orders:
            is_reduce = bool(o.get("reduceOnly"))
            link_id = str(o.get("orderLinkId") or "")
            if (not is_reduce) or link_id.startswith(ENTRY_LINK_PREFIX):
                if self.cancel_order(str(o["symbol"]), str(o["orderId"])):
                    cancelled += 1
        rem_entries = [
            o
            for o in self.fetch_open_orders()
            if (not bool(o.get("reduceOnly"))) or str(o.get("orderLinkId") or "").startswith(ENTRY_LINK_PREFIX)
        ]
        if rem_entries:
            raise EnvelopeError(f"failed to clear all entry open orders ({len(rem_entries)} remaining)")
        return cancelled

    def place_post_only_limit(
        self,
        *,
        symbol: str,
        side: str,
        qty: float,
        price: float,
        reduce_only: bool,
        order_link_id: str,
        inst: InstrumentMeta,
        nav_usd: float,
    ) -> Tuple[str, str]:
        """Submit a strictly PostOnly limit order enforcing envelope size & identity caps."""
        self._require_envelope_valid(nav_usd=nav_usd, reduce_only=reduce_only, require_confirm=True)
        q_qty = quantize_down(qty, inst.qty_step)
        q_px = quantize_down(price, inst.tick_size) if side == "Buy" else quantize_up(price, inst.tick_size)
        if q_qty <= 0.0 or q_px <= 0.0:
            raise EnvelopeError(f"invalid quantized order for {symbol}: qty={q_qty}, px={q_px}")
        notional = q_qty * q_px
        if notional > self.envelope.max_order_usd:
            raise EnvelopeError(
                f"order notional {notional:.2f} on {symbol} (reduce_only={reduce_only}) "
                f"exceeds envelope max_order_usd {self.envelope.max_order_usd:.2f}"
            )
        if not reduce_only:
            if q_qty < inst.min_order_qty or notional < inst.min_notional_usd:
                raise EnvelopeError(f"entry below exchange minimum on {symbol}: notional={notional:.2f}")
        body = {
            "category": "linear",
            "symbol": symbol,
            "side": side,
            "orderType": "Limit",
            "qty": format_quantized(q_qty, inst.qty_step),
            "price": format_quantized(q_px, inst.tick_size),
            "timeInForce": "PostOnly",
            "reduceOnly": bool(reduce_only),
            "positionIdx": 0,
            "orderLinkId": order_link_id[:36],
        }
        res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
        order_id = str((res.get("result") or {}).get("orderId") or "")
        if not order_id:
            raise EnvelopeError(f"Bybit /v5/order/create returned empty orderId for {symbol}")
        try:
            status, _, _ = self.fetch_order_status(symbol, order_id)
        except Exception:
            # Order creation succeeded on Bybit (order_id confirmed); NEVER drop order_id on status-query
            # failure so caller retains concurrency occupancy until reconciliation resolves terminal status.
            return order_id, "Unknown"
        return order_id, status

    def place_ioc_reduce_only(
        self,
        *,
        symbol: str,
        side: str,
        qty: float,
        bid1: float,
        ask1: float,
        inst: InstrumentMeta,
        order_link_id: str,
        nav_usd: float,
    ) -> Tuple[str, str, float, float]:
        """Submit slippage-capped IOC reduce-only exit order (enforces envelope max_slippage_bps)."""
        self._require_envelope_valid(nav_usd=nav_usd, reduce_only=True, require_confirm=True)
        q_qty = quantize_down(qty, inst.qty_step)
        if q_qty <= 0.0:
            raise EnvelopeError(f"invalid reduce-only exit qty for {symbol}: {qty}")
        eff_slip_bps = min(self.spec.max_slippage_bps, self.envelope.max_slippage_bps)
        d_slip_bps = Decimal(str(eff_slip_bps))
        d_tick = Decimal(str(inst.tick_size))
        if d_tick <= 0:
            raise EnvelopeError(f"invalid tick_size for {symbol}: {inst.tick_size}")
        if side == "Sell":
            if not (math.isfinite(bid1) and bid1 > 0.0):
                raise EnvelopeError(f"missing bid1 for Sell exit on {symbol}")
            d_ref_bbo = Decimal(str(bid1))
            raw_floor = d_ref_bbo * (Decimal(1) - d_slip_bps / Decimal(10000))
            d_q_px = (raw_floor / d_tick).to_integral_value(rounding=ROUND_UP) * d_tick
            actual_slip_bps = (d_ref_bbo - d_q_px) / d_ref_bbo * Decimal(10000)
        else:
            if not (math.isfinite(ask1) and ask1 > 0.0):
                raise EnvelopeError(f"missing ask1 for Buy exit on {symbol}")
            d_ref_bbo = Decimal(str(ask1))
            raw_ceil = d_ref_bbo * (Decimal(1) + d_slip_bps / Decimal(10000))
            d_q_px = (raw_ceil / d_tick).to_integral_value(rounding=ROUND_DOWN) * d_tick
            actual_slip_bps = (d_q_px - d_ref_bbo) / d_ref_bbo * Decimal(10000)
        q_px = float(d_q_px)
        if d_q_px <= 0 or q_px <= 0.0:
            raise EnvelopeError(f"invalid quantized IOC limit price for {symbol}: {q_px}")
        if actual_slip_bps > d_slip_bps:
            raise EnvelopeError(
                f"quantized IOC price {d_q_px} on {symbol} ({side}) breaches envelope max_slippage_bps "
                f"{d_slip_bps} (actual={actual_slip_bps:.4f}bp)"
            )
        d_ref_px = max(d_q_px, d_ref_bbo)
        d_notional = Decimal(str(q_qty)) * d_ref_px
        if d_notional > Decimal(str(self.envelope.max_order_usd)):
            raise EnvelopeError(
                f"reduce-only IOC notional {float(d_notional):.2f} on {symbol} exceeds envelope max_order_usd "
                f"{self.envelope.max_order_usd:.2f}; slice exit before submission"
            )

        body = {
            "category": "linear",
            "symbol": symbol,
            "side": side,
            "orderType": "Limit",
            "qty": format_quantized(q_qty, inst.qty_step),
            "price": format_quantized(d_q_px, inst.tick_size),
            "timeInForce": "IOC",
            "reduceOnly": True,
            "positionIdx": 0,
            "orderLinkId": order_link_id[:36],
        }
        res = self._signed_request("POST", "/v5/order/create", json.dumps(body, separators=(",", ":")))
        order_id = str((res.get("result") or {}).get("orderId") or "")
        if not order_id:
            raise EnvelopeError(f"Bybit IOC /v5/order/create returned empty orderId for {symbol}")
        try:
            status, exec_qty, avg_px = self.fetch_order_status(symbol, order_id)
        except Exception:
            # IOC order creation succeeded (order_id confirmed); preserve order_id for next reconciliation poll.
            return order_id, "Unknown", 0.0, 0.0
        return order_id, status, exec_qty, avg_px
