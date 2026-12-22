"""Pure-stdlib HTTPS-only Bybit V5 public market-data client for Engine 3A (4h scan + 1h monitor)."""

from __future__ import annotations

import datetime
import json
import ssl
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Dict, Mapping, Optional, Sequence, Tuple

from .signals import Bar4hSeries
from .spec import is_eligible_altcoin_symbol

ONE_H_MS = 3_600_000
FOUR_H_MS = 4 * ONE_H_MS
ALLOWED_MARKET_DATA_HOSTS = frozenset({"api.bybit.com"})
_TLS_CONTEXT = ssl.create_default_context()


def _build_https_only_opener() -> urllib.request.OpenerDirector:
    opener = urllib.request.OpenerDirector()
    opener.add_handler(urllib.request.HTTPSHandler(context=_TLS_CONTEXT))
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    return opener


_HTTPS_OPENER = _build_https_only_opener()


@dataclass(frozen=True)
class InstrumentMeta:
    symbol: str
    bybit_symbol: str
    status: str
    qty_step: str
    min_order_qty: float
    min_notional_usd: float
    tick_size: str


@dataclass(frozen=True)
class ScanMarketSnapshot:
    fetched_at_utc: datetime.datetime
    last_closed_4h_bar_ms: int
    btc_series: Bar4hSeries
    alt_series_by_symbol: Dict[str, Bar4hSeries]
    live_bbo: Dict[str, Tuple[float, float]]
    instruments: Dict[str, InstrumentMeta]


def _http_get_json(url: str, timeout_sec: float = 15.0, retries: int = 3) -> Optional[object]:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or parsed.hostname not in ALLOWED_MARKET_DATA_HOSTS:
        raise ValueError(f"disallowed market data URL: {url}")

    for attempt in range(retries):
        try:
            req = urllib.request.Request(
                url,
                headers={"User-Agent": "monday-demon-oi-breakout/1.0"},
                method="GET",
            )
            with _HTTPS_OPENER.open(req, timeout=timeout_sec) as resp:
                if 200 <= getattr(resp, "status", 200) < 300:
                    return json.loads(resp.read().decode("utf-8"))
        except Exception:
            pass
        if attempt + 1 < retries:
            time.sleep(0.35 * (attempt + 1))
    return None


def compute_last_closed_4h_bar_open_ms(now_utc: datetime.datetime) -> int:
    """Return open timestamp (ms) of the most recently CLOSED UTC 4h candle."""
    now_ms = int(now_utc.timestamp() * 1000)
    cur_bar_open_ms = (now_ms // FOUR_H_MS) * FOUR_H_MS
    return cur_bar_open_ms - FOUR_H_MS


def _fetch_all_linear_instruments_and_tickers() -> Tuple[Dict[str, dict], Dict[str, dict]]:
    inst_by_bb: Dict[str, dict] = {}
    cursor = ""
    while True:
        url = "https://api.bybit.com/v5/market/instruments-info?category=linear&limit=1000"
        if cursor:
            url = f"{url}&cursor={urllib.parse.quote(cursor, safe='')}"
        inst_raw = _http_get_json(url)
        if not isinstance(inst_raw, dict) or inst_raw.get("retCode") != 0:
            raise RuntimeError("failed to fetch Bybit V5 instruments-info")
        res = inst_raw.get("result", {})
        for it in res.get("list") or []:
            inst_by_bb[str(it["symbol"])] = it
        next_cursor = str(res.get("nextPageCursor") or "")
        if not next_cursor or next_cursor == cursor:
            break
        cursor = next_cursor

    tick_raw = _http_get_json("https://api.bybit.com/v5/market/tickers?category=linear")
    if not isinstance(tick_raw, dict) or tick_raw.get("retCode") != 0:
        raise RuntimeError("failed to fetch Bybit V5 tickers")
    tick_by_bb = {str(it["symbol"]): it for it in tick_raw["result"]["list"]}
    return inst_by_bb, tick_by_bb


def _parse_instrument(sym: str, it: Mapping[str, object]) -> InstrumentMeta:
    lf = it.get("lotSizeFilter", {}) if isinstance(it.get("lotSizeFilter"), Mapping) else {}
    pf = it.get("priceFilter", {}) if isinstance(it.get("priceFilter"), Mapping) else {}
    return InstrumentMeta(
        symbol=sym,
        bybit_symbol=sym,
        status=str(it.get("status", "UNKNOWN")),
        qty_step=str(lf.get("qtyStep", "0.001")),
        min_order_qty=float(lf.get("minOrderQty", 0.0)),
        min_notional_usd=float(lf.get("minNotionalValue", 5.0)),
        tick_size=str(pf.get("tickSize", "0.0001")),
    )


def fetch_instruments_and_bbo(
    symbols: Sequence[str],
) -> Tuple[Dict[str, InstrumentMeta], Dict[str, Tuple[float, float]]]:
    """Fetch official Bybit V5 instrument metadata and live L1 BBO for requested symbols."""
    if not symbols:
        return {}, {}
    inst_by_bb, tick_by_bb = _fetch_all_linear_instruments_and_tickers()
    instruments: Dict[str, InstrumentMeta] = {}
    live_bbo: Dict[str, Tuple[float, float]] = {}
    for sym in symbols:
        it = inst_by_bb.get(sym)
        if it is not None:
            instruments[sym] = _parse_instrument(sym, it)
        tk = tick_by_bb.get(sym)
        if tk is not None:
            try:
                b1 = float(tk.get("bid1Price") or 0.0)
                a1 = float(tk.get("ask1Price") or 0.0)
                if b1 > 0.0 and a1 > b1:
                    live_bbo[sym] = (b1, a1)
            except (TypeError, ValueError):
                pass
    return instruments, live_bbo


def _fetch_one_4h_series(
    sym: str,
    bar_grid_ms: Tuple[int, ...],
    fetch_oi_and_premium: bool,
) -> Tuple[str, Bar4hSeries]:
    start_ms = bar_grid_ms[0]
    end_ms = bar_grid_ms[-1] + FOUR_H_MS - 1
    b_idx = {t: i for i, t in enumerate(bar_grid_ms)}
    n = len(bar_grid_ms)
    high = [float("nan")] * n
    low = [float("nan")] * n
    close = [float("nan")] * n
    turnover = [float("nan")] * n
    oi = [float("nan")] * n
    prem = [float("nan")] * n

    # 1) 4h klines (limit=200 covers up to 33.3 days in one call)
    kl = _http_get_json(
        f"https://api.bybit.com/v5/market/kline?category=linear&symbol={sym}&interval=240&start={start_ms}&end={end_ms}&limit=200"
    )
    if isinstance(kl, dict) and kl.get("retCode") == 0:
        for it in kl["result"]["list"]:
            t = int(it[0])
            idx = b_idx.get(t)
            if idx is not None:
                high[idx] = float(it[2])
                low[idx] = float(it[3])
                close[idx] = float(it[4])
                turnover[idx] = float(it[6])

    if fetch_oi_and_premium:
        # 2) 4h coin-denominated OI (last 55 bars covers >= 43 bars = 7d)
        oi_start = bar_grid_ms[max(0, n - 55)]
        oi_d = _http_get_json(
            f"https://api.bybit.com/v5/market/open-interest?category=linear&symbol={sym}&intervalTime=4h&startTime={oi_start}&endTime={end_ms}&limit=200"
        )
        if isinstance(oi_d, dict) and oi_d.get("retCode") == 0:
            for it in oi_d["result"]["list"]:
                t = (int(it["timestamp"]) // FOUR_H_MS) * FOUR_H_MS
                idx = b_idx.get(t)
                if idx is not None:
                    oi[idx] = float(it["openInterest"])

        # 3) 4h Perp-Index Premium close (last 18 bars covers >= 6 bars = 24h)
        pr_start = bar_grid_ms[max(0, n - 18)]
        pr_d = _http_get_json(
            f"https://api.bybit.com/v5/market/premium-index-price-kline?category=linear&symbol={sym}&interval=240&start={pr_start}&end={end_ms}&limit=200"
        )
        if isinstance(pr_d, dict) and pr_d.get("retCode") == 0:
            for it in pr_d["result"]["list"]:
                t = int(it[0])
                idx = b_idx.get(t)
                if idx is not None:
                    prem[idx] = float(it[4])

    return sym, Bar4hSeries(
        symbol=sym,
        bar_ts_ms=bar_grid_ms,
        high=tuple(high),
        low=tuple(low),
        close=tuple(close),
        turnover_usd=tuple(turnover),
        oi_contracts=tuple(oi),
        premium_close=tuple(prem),
    )


def fetch_4h_scan_snapshot(
    now_utc: Optional[datetime.datetime] = None,
    btc_lookback_bars: int = 180,
    alt_lookback_bars: int = 96,
    min_ticker_turn24_usd: float = 3_000_000.0,
    extra_symbols: Sequence[str] = (),
    max_workers: int = 8,
) -> ScanMarketSnapshot:
    """Fetch strictly closed 4h history for BTCUSDT and all liquid pure-crypto altcoin perps."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    last_bar_ms = compute_last_closed_4h_bar_open_ms(now)
    btc_grid = tuple(last_bar_ms - (btc_lookback_bars - 1 - i) * FOUR_H_MS for i in range(btc_lookback_bars))
    alt_grid = tuple(last_bar_ms - (alt_lookback_bars - 1 - i) * FOUR_H_MS for i in range(alt_lookback_bars))

    inst_by_bb, tick_by_bb = _fetch_all_linear_instruments_and_tickers()
    extra_set = {s.strip().upper() for s in extra_symbols if s and s.strip()}

    alt_syms: list[str] = []
    for sym, it in sorted(inst_by_bb.items()):
        if it.get("contractType") != "LinearPerpetual":
            continue
        if it.get("quoteCoin") != "USDT":
            continue
        if it.get("status") != "Trading":
            continue
        if not is_eligible_altcoin_symbol(sym):
            continue
        tk = tick_by_bb.get(sym)
        try:
            turn24 = float(tk.get("turnover24h") or 0.0) if tk is not None else 0.0
        except (TypeError, ValueError):
            turn24 = 0.0
        if turn24 >= min_ticker_turn24_usd or sym in extra_set:
            alt_syms.append(sym)

    for sym in sorted(extra_set):
        if sym not in alt_syms and sym in inst_by_bb and sym != "BTCUSDT":
            alt_syms.append(sym)

    alt_series: Dict[str, Bar4hSeries] = {}
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        btc_fut = pool.submit(_fetch_one_4h_series, "BTCUSDT", btc_grid, False)
        alt_futs = [pool.submit(_fetch_one_4h_series, sym, alt_grid, True) for sym in alt_syms]
        _, btc_series = btc_fut.result()
        for fut in alt_futs:
            sym, ds = fut.result()
            alt_series[sym] = ds

    all_syms = tuple(dict.fromkeys(("BTCUSDT", *alt_syms, *extra_set)))
    instruments, live_bbo = fetch_instruments_and_bbo(all_syms)
    fetched_at = datetime.datetime.now(tz=datetime.timezone.utc)

    return ScanMarketSnapshot(
        fetched_at_utc=fetched_at,
        last_closed_4h_bar_ms=last_bar_ms,
        btc_series=btc_series,
        alt_series_by_symbol=alt_series,
        live_bbo=live_bbo,
        instruments=instruments,
    )


def fetch_1h_high_low_since(
    bybit_symbol: str,
    start_ms_inclusive: int,
    end_ms_inclusive: int,
) -> Optional[Tuple[float, float, int]]:
    """Fetch max high and min low across CLOSED 1h candles opening >= start_ms_inclusive.

    Returns (max_high, min_low, latest_closed_bar_open_ms) or None if no closed post-entry 1h bar exists.
    """
    if end_ms_inclusive < start_ms_inclusive + ONE_H_MS:
        return None
    kl = _http_get_json(
        f"https://api.bybit.com/v5/market/kline?category=linear&symbol={bybit_symbol}&interval=60&start={start_ms_inclusive}&end={end_ms_inclusive}&limit=200"
    )
    if not isinstance(kl, dict) or kl.get("retCode") != 0:
        return None
    lst = kl["result"]["list"]
    if not lst:
        return None
    max_h = 0.0
    min_l = float("inf")
    latest_ts = 0
    for it in lst:
        t = int(it[0])
        if t < start_ms_inclusive or (t + ONE_H_MS) > end_ms_inclusive:
            continue
        h = float(it[2])
        l = float(it[3])
        if h > max_h:
            max_h = h
        if l > 0.0 and l < min_l:
            min_l = l
        if t > latest_ts:
            latest_ts = t
    if max_h <= 0.0 or not (min_l < float("inf")) or latest_ts <= 0:
        return None
    return max_h, min_l, latest_ts


def fetch_funding_between(
    bybit_symbol: str,
    start_ms_exclusive: int,
    end_ms_inclusive: int,
) -> Optional[float]:
    """Sum official Bybit V5 funding settlements strictly in (start_ms_exclusive, end_ms_inclusive]."""
    if end_ms_inclusive <= start_ms_exclusive:
        return 0.0
    total = 0.0
    cur_end = end_ms_inclusive
    while cur_end > start_ms_exclusive:
        fr_d = _http_get_json(
            f"https://api.bybit.com/v5/market/funding/history?category=linear&symbol={bybit_symbol}&endTime={cur_end}&limit=200"
        )
        if not isinstance(fr_d, dict) or fr_d.get("retCode") != 0:
            return None
        lst = fr_d["result"]["list"]
        if not lst:
            break
        min_t = cur_end
        for it in lst:
            ts = int(it["fundingRateTimestamp"])
            if start_ms_exclusive < ts <= end_ms_inclusive:
                total += float(it["fundingRate"])
            if ts < min_t:
                min_t = ts
        if min_t >= cur_end or len(lst) < 200:
            break
        cur_end = min_t - 1000
    return total
