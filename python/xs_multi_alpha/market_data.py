"""Live official Bybit V5 & Binance Futures public market-data client (pure stdlib).

Strictly filters daily bars to CLOSED UTC days (`bar_open_ms + 86_400_000 <= now_utc_ms`)
so running at any hour of the day never leaks partial-day highs, closes, or OI.
"""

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

from .signals import Bar4hOverlaySeries, DailySeries
from .spec import BINANCE_SYMBOL_MAP, BYBIT_SYMBOL_MAP, CANON_40_SYMBOLS, is_pure_crypto_symbol

ONE_H_MS = 3_600_000
FOUR_H_MS = 4 * ONE_H_MS
DAY_MS = 86_400_000
ALLOWED_MARKET_DATA_HOSTS = frozenset({"api.bybit.com", "fapi.binance.com"})
_TLS_CONTEXT = ssl.create_default_context()


def _build_https_only_opener() -> urllib.request.OpenerDirector:
    """Build a strict HTTPS-only OpenerDirector (no FileHandler, HTTPHandler, or FTPHandler)."""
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
class LiveMarketSnapshot:
    fetched_at_utc: datetime.datetime
    last_closed_day_ms: int
    series_by_symbol: Dict[str, DailySeries]
    live_bbo: Dict[str, Tuple[float, float]]  # canonical_sym -> (bid1, ask1)
    instruments: Dict[str, InstrumentMeta]
    recent_funding_24h: Dict[str, float]  # canonical_sym -> last 24h Bybit funding sum


@dataclass(frozen=True)
class Breakout4hOverlaySnapshot:
    fetched_at_utc: datetime.datetime
    last_closed_4h_bar_ms: int
    btc_series: Bar4hOverlaySeries
    alt_series_by_symbol: Dict[str, Bar4hOverlaySeries]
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
                headers={"User-Agent": "monday-xs-multi-alpha/1.0"},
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


def compute_last_closed_utc_day_ms(now_utc: datetime.datetime) -> int:
    """Return open timestamp (ms) of the most recently CLOSED UTC daily candle."""
    now_ms = int(now_utc.timestamp() * 1000)
    today_open_ms = (now_ms // DAY_MS) * DAY_MS
    return today_open_ms - DAY_MS


def _fetch_all_bybit_linear_instruments_and_tickers() -> Tuple[Dict[str, dict], Dict[str, dict]]:
    """Fetch all Bybit V5 linear instruments (paginated) and tickers."""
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


def _parse_instrument_meta(sym: str, bbs: str, it: Mapping[str, object]) -> InstrumentMeta:
    lf = it.get("lotSizeFilter", {}) if isinstance(it.get("lotSizeFilter"), Mapping) else {}
    pf = it.get("priceFilter", {}) if isinstance(it.get("priceFilter"), Mapping) else {}
    return InstrumentMeta(
        symbol=sym,
        bybit_symbol=bbs,
        status=str(it.get("status", "UNKNOWN")),
        qty_step=str(lf.get("qtyStep", "0.001")),
        min_order_qty=float(lf.get("minOrderQty", 0.0)),
        min_notional_usd=float(lf.get("minNotionalValue", 5.0)),
        tick_size=str(pf.get("tickSize", "0.0001")),
    )


def fetch_bybit_instruments_and_bbo(
    symbols: Sequence[str] = CANON_40_SYMBOLS,
    bybit_map: Mapping[str, str] = BYBIT_SYMBOL_MAP,
) -> Tuple[Dict[str, InstrumentMeta], Dict[str, Tuple[float, float]]]:
    """Fetch official Bybit V5 linear instruments metadata and live L1 BBO."""
    if not symbols:
        return {}, {}
    inst_by_bb, tick_by_bb = _fetch_all_bybit_linear_instruments_and_tickers()

    instruments: Dict[str, InstrumentMeta] = {}
    live_bbo: Dict[str, Tuple[float, float]] = {}

    for sym in symbols:
        bbs = bybit_map.get(sym, sym)
        it = inst_by_bb.get(bbs)
        if it is not None:
            instruments[sym] = _parse_instrument_meta(sym, bbs, it)
        tk = tick_by_bb.get(bbs)
        if tk is not None:
            try:
                b1 = float(tk.get("bid1Price") or 0.0)
                a1 = float(tk.get("ask1Price") or 0.0)
                if b1 > 0.0 and a1 > b1:
                    live_bbo[sym] = (b1, a1)
            except (TypeError, ValueError):
                pass
    return instruments, live_bbo


def fetch_bybit_funding_by_day_between(
    bybit_symbol: str,
    start_ms_exclusive: int,
    end_ms_inclusive: int,
) -> Optional[Dict[int, float]]:
    """Sum official Bybit V5 funding settlements strictly in (start_ms_exclusive, end_ms_inclusive] grouped by UTC day open ms."""
    if end_ms_inclusive <= start_ms_exclusive:
        return {}
    by_day: Dict[int, float] = {}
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
                td = (ts // DAY_MS) * DAY_MS
                by_day[td] = by_day.get(td, 0.0) + float(it["fundingRate"])
            if ts < min_t:
                min_t = ts
        if min_t >= cur_end or len(lst) < 200:
            break
        cur_end = min_t - 1000
    return by_day


def fetch_bybit_funding_between(
    bybit_symbol: str,
    start_ms_exclusive: int,
    end_ms_inclusive: int,
) -> float:
    """Sum official Bybit V5 funding settlements strictly in (start_ms_exclusive, end_ms_inclusive]."""
    by_day = fetch_bybit_funding_by_day_between(bybit_symbol, start_ms_exclusive, end_ms_inclusive)
    if by_day is None:
        return float("nan")
    return sum(by_day.values())


def _fetch_one_symbol_history(
    sym: str,
    bbs: str,
    bns: str,
    day_grid_ms: Tuple[int, ...],
) -> Tuple[str, DailySeries, float]:
    start_ms = day_grid_ms[0]
    end_ms = day_grid_ms[-1] + DAY_MS - 1
    d_idx = {t: i for i, t in enumerate(day_grid_ms)}
    n = len(day_grid_ms)
    high = [float("nan")] * n
    close = [float("nan")] * n
    oi = [float("nan")] * n
    # Keep missing funding strictly NaN (never fabricate 0.0 when an endpoint fails or truncates).
    fr_bb = [float("nan")] * n
    fr_bn = [float("nan")] * n

    # 1) Official Bybit V5 daily klines (strictly closed bars within day_grid_ms)
    kl = _http_get_json(
        f"https://api.bybit.com/v5/market/kline?category=linear&symbol={bbs}&interval=D&start={start_ms}&end={end_ms}&limit=200"
    )
    if isinstance(kl, dict) and kl.get("retCode") == 0:
        for it in kl["result"]["list"]:
            t = int(it[0])
            idx = d_idx.get(t)
            if idx is not None:
                high[idx] = float(it[2])
                close[idx] = float(it[4])

    # 2) Official Bybit V5 daily Open Interest (contracts)
    oi_d = _http_get_json(
        f"https://api.bybit.com/v5/market/open-interest?category=linear&symbol={bbs}&intervalTime=1d&startTime={start_ms}&endTime={end_ms}&limit=200"
    )
    if isinstance(oi_d, dict) and oi_d.get("retCode") == 0:
        for it in oi_d["result"]["list"]:
            t = (int(it["timestamp"]) // DAY_MS) * DAY_MS
            idx = d_idx.get(t)
            if idx is not None:
                oi[idx] = float(it["openInterest"])

    # 3) Official Bybit V5 funding history (last 14 days sufficient for 7d Carry + 24h accrual)
    fr_start_ms = max(start_ms, day_grid_ms[-1] - 14 * DAY_MS)
    bb_acc: Dict[int, float] = {}
    bb_cnt: Dict[int, int] = {}
    bb_fetch_ok = True
    cur_end = end_ms
    while cur_end >= fr_start_ms:
        fr_d = _http_get_json(
            f"https://api.bybit.com/v5/market/funding/history?category=linear&symbol={bbs}&endTime={cur_end}&limit=200"
        )
        if not isinstance(fr_d, dict) or fr_d.get("retCode") != 0:
            bb_fetch_ok = False
            break
        lst = fr_d["result"]["list"]
        if not lst:
            break
        min_t = cur_end
        for it in lst:
            ts = int(it["fundingRateTimestamp"])
            if fr_start_ms <= ts <= end_ms:
                td = (ts // DAY_MS) * DAY_MS
                idx = d_idx.get(td)
                if idx is not None:
                    bb_acc[idx] = bb_acc.get(idx, 0.0) + float(it["fundingRate"])
                    bb_cnt[idx] = bb_cnt.get(idx, 0) + 1
            if ts < min_t:
                min_t = ts
        if min_t >= cur_end or len(lst) < 200:
            break
        cur_end = min_t - 1000

    if bb_fetch_ok:
        for idx, total in bb_acc.items():
            if bb_cnt.get(idx, 0) > 0:
                fr_bb[idx] = total

    # 4) Official Binance Futures funding history (last 14 days)
    bn_acc: Dict[int, float] = {}
    bn_cnt: Dict[int, int] = {}
    bn_d = _http_get_json(
        f"https://fapi.binance.com/fapi/v1/fundingRate?symbol={bns}&startTime={fr_start_ms}&endTime={end_ms}&limit=1000"
    )
    if isinstance(bn_d, list):
        for it in bn_d:
            ts = int(it["fundingTime"])
            if fr_start_ms <= ts <= end_ms:
                td = (ts // DAY_MS) * DAY_MS
                idx = d_idx.get(td)
                if idx is not None:
                    bn_acc[idx] = bn_acc.get(idx, 0.0) + float(it["fundingRate"])
                    bn_cnt[idx] = bn_cnt.get(idx, 0) + 1
        for idx, total in bn_acc.items():
            if bn_cnt.get(idx, 0) > 0:
                fr_bn[idx] = total

    ds = DailySeries(
        symbol=sym,
        day_ts_ms=day_grid_ms,
        high=tuple(high),
        close=tuple(close),
        oi_contracts=tuple(oi),
        fr_bybit_daily=tuple(fr_bb),
        fr_binance_daily=tuple(fr_bn),
    )
    return sym, ds, fr_bb[-1]


def fetch_live_market_snapshot(
    now_utc: Optional[datetime.datetime] = None,
    lookback_days: int = 75,
    symbols: Sequence[str] = CANON_40_SYMBOLS,
    bybit_map: Mapping[str, str] = BYBIT_SYMBOL_MAP,
    binance_map: Mapping[str, str] = BINANCE_SYMBOL_MAP,
    max_workers: int = 8,
) -> LiveMarketSnapshot:
    """Fetch strictly closed UTC daily history + live BBO + instruments metadata."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    last_closed_ms = compute_last_closed_utc_day_ms(now)
    day_grid = tuple(last_closed_ms - (lookback_days - 1 - i) * DAY_MS for i in range(lookback_days))

    instruments, live_bbo = fetch_bybit_instruments_and_bbo(symbols, bybit_map)
    # Record actual BBO capture time BEFORE history fan-out so slow fetches cannot bypass staleness checks.
    bbo_captured_at_utc = datetime.datetime.now(tz=datetime.timezone.utc)
    trading_syms = [
        s for s in symbols if (s in instruments and instruments[s].status == "Trading")
    ]

    series_by_symbol: Dict[str, DailySeries] = {}
    recent_funding_24h: Dict[str, float] = {}
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        futs = [
            pool.submit(_fetch_one_symbol_history, s, bybit_map[s], binance_map[s], day_grid)
            for s in trading_syms
        ]
        for fut in futs:
            sym, ds, last_fr = fut.result()
            series_by_symbol[sym] = ds
            recent_funding_24h[sym] = last_fr

    # Refresh live BBO right after history fan-out so quotes are fresh and accurately timestamped.
    instruments, live_bbo = fetch_bybit_instruments_and_bbo(symbols, bybit_map)
    bbo_captured_at_utc = datetime.datetime.now(tz=datetime.timezone.utc)

    return LiveMarketSnapshot(
        fetched_at_utc=bbo_captured_at_utc,
        last_closed_day_ms=last_closed_ms,
        series_by_symbol=series_by_symbol,
        live_bbo=live_bbo,
        instruments=instruments,
        recent_funding_24h=recent_funding_24h,
    )


def _fetch_one_full_market_bybit_history(
    sym: str,
    day_grid_ms: Tuple[int, ...],
) -> Tuple[str, DailySeries, float]:
    """Fetch Bybit-native closed UTC daily kline (incl. turnover), OI, premium index, and funding."""
    start_ms = day_grid_ms[0]
    end_ms = day_grid_ms[-1] + DAY_MS - 1
    d_idx = {t: i for i, t in enumerate(day_grid_ms)}
    n = len(day_grid_ms)
    high = [float("nan")] * n
    close = [float("nan")] * n
    turnover = [float("nan")] * n
    oi = [float("nan")] * n
    prem = [float("nan")] * n
    fr_bb = [float("nan")] * n
    fr_bn = [float("nan")] * n

    # 1) Daily klines (high, close, quote turnover USD)
    kl = _http_get_json(
        f"https://api.bybit.com/v5/market/kline?category=linear&symbol={sym}&interval=D&start={start_ms}&end={end_ms}&limit=200"
    )
    if isinstance(kl, dict) and kl.get("retCode") == 0:
        for it in kl["result"]["list"]:
            t = int(it[0])
            idx = d_idx.get(t)
            if idx is not None:
                high[idx] = float(it[2])
                close[idx] = float(it[4])
                turnover[idx] = float(it[6])

    # 2) Daily coin-denominated Open Interest: Bybit intervalTime=1d stamps each 00:00 UTC
    #    point-in-time snapshot, so closed UTC day D ([D, D + DAY_MS)) ends at snapshot D + DAY_MS.
    oi_start_ms = start_ms + DAY_MS
    oi_end_ms = day_grid_ms[-1] + DAY_MS
    oi_d = _http_get_json(
        f"https://api.bybit.com/v5/market/open-interest?category=linear&symbol={sym}&intervalTime=1d&startTime={oi_start_ms}&endTime={oi_end_ms}&limit=200"
    )
    if isinstance(oi_d, dict) and oi_d.get("retCode") == 0:
        for it in oi_d["result"]["list"]:
            t = (int(it["timestamp"]) // DAY_MS) * DAY_MS
            idx = d_idx.get(t - DAY_MS)
            if idx is not None:
                oi[idx] = float(it["openInterest"])

    # 3) Daily Perp-Index Premium close
    pr_d = _http_get_json(
        f"https://api.bybit.com/v5/market/premium-index-price-kline?category=linear&symbol={sym}&interval=D&start={start_ms}&end={end_ms}&limit=200"
    )
    if isinstance(pr_d, dict) and pr_d.get("retCode") == 0:
        for it in pr_d["result"]["list"]:
            t = int(it[0])
            idx = d_idx.get(t)
            if idx is not None:
                prem[idx] = float(it[4])

    # 4) Last 10d Bybit funding history (sufficient for fr_3d, fr_1d, and weekly accrual)
    fr_start_ms = max(start_ms, day_grid_ms[-1] - 10 * DAY_MS)
    bb_acc: Dict[int, float] = {}
    bb_cnt: Dict[int, int] = {}
    bb_fetch_ok = True
    cur_end = end_ms
    while cur_end >= fr_start_ms:
        fr_d = _http_get_json(
            f"https://api.bybit.com/v5/market/funding/history?category=linear&symbol={sym}&endTime={cur_end}&limit=200"
        )
        if not isinstance(fr_d, dict) or fr_d.get("retCode") != 0:
            bb_fetch_ok = False
            break
        lst = fr_d["result"]["list"]
        if not lst:
            break
        min_t = cur_end
        for it in lst:
            ts = int(it["fundingRateTimestamp"])
            if fr_start_ms <= ts <= end_ms:
                td = (ts // DAY_MS) * DAY_MS
                idx = d_idx.get(td)
                if idx is not None:
                    bb_acc[idx] = bb_acc.get(idx, 0.0) + float(it["fundingRate"])
                    bb_cnt[idx] = bb_cnt.get(idx, 0) + 1
            if ts < min_t:
                min_t = ts
        if min_t >= cur_end or len(lst) < 200:
            break
        cur_end = min_t - 1000

    if bb_fetch_ok:
        for idx, total in bb_acc.items():
            if bb_cnt.get(idx, 0) > 0:
                fr_bb[idx] = total

    ds = DailySeries(
        symbol=sym,
        day_ts_ms=day_grid_ms,
        high=tuple(high),
        close=tuple(close),
        oi_contracts=tuple(oi),
        fr_bybit_daily=tuple(fr_bb),
        fr_binance_daily=tuple(fr_bn),
        turnover_usd=tuple(turnover),
        premium_daily=tuple(prem),
    )
    return sym, ds, fr_bb[-1]


def fetch_full_market_bybit_snapshot(
    now_utc: Optional[datetime.datetime] = None,
    lookback_days: int = 40,
    min_ticker_turn24_usd: float = 3_000_000.0,
    extra_symbols: Sequence[str] = (),
    max_workers: int = 8,
) -> LiveMarketSnapshot:
    """Dynamically discover all liquid Trading pure-crypto Bybit USDT perps and fetch closed daily history."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    last_closed_ms = compute_last_closed_utc_day_ms(now)
    day_grid = tuple(last_closed_ms - (lookback_days - 1 - i) * DAY_MS for i in range(lookback_days))

    inst_by_bb, tick_by_bb = _fetch_all_bybit_linear_instruments_and_tickers()
    extra_set = {s.strip().upper() for s in extra_symbols if s and s.strip()}

    candidate_syms: list[str] = []
    for sym, it in sorted(inst_by_bb.items()):
        if it.get("contractType") != "LinearPerpetual":
            continue
        if it.get("quoteCoin") != "USDT":
            continue
        if it.get("status") != "Trading":
            continue
        if bool(it.get("isPreListing", False)):
            continue
        sym_type = str(it.get("symbolType") or "").strip().lower()
        if sym_type not in ("", "innovation"):
            continue
        if not is_pure_crypto_symbol(sym):
            continue
        tk = tick_by_bb.get(sym)
        try:
            turn24 = float(tk.get("turnover24h") or 0.0) if tk is not None else 0.0
        except (TypeError, ValueError):
            turn24 = 0.0
        if turn24 >= min_ticker_turn24_usd or sym in extra_set:
            candidate_syms.append(sym)

    for sym in sorted(extra_set):
        if sym not in candidate_syms and sym in inst_by_bb:
            candidate_syms.append(sym)

    series_by_symbol: Dict[str, DailySeries] = {}
    recent_funding_24h: Dict[str, float] = {}
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        futs = [
            pool.submit(_fetch_one_full_market_bybit_history, sym, day_grid)
            for sym in candidate_syms
        ]
        for fut in futs:
            sym, ds, last_fr = fut.result()
            series_by_symbol[sym] = ds
            recent_funding_24h[sym] = last_fr

    # Refresh live BBO and instrument metadata right after history fan-out.
    id_map = {s: s for s in candidate_syms}
    instruments, live_bbo = fetch_bybit_instruments_and_bbo(candidate_syms, id_map)
    bbo_captured_at_utc = datetime.datetime.now(tz=datetime.timezone.utc)

    return LiveMarketSnapshot(
        fetched_at_utc=bbo_captured_at_utc,
        last_closed_day_ms=last_closed_ms,
        series_by_symbol=series_by_symbol,
        live_bbo=live_bbo,
        instruments=instruments,
        recent_funding_24h=recent_funding_24h,
    )


def compute_last_closed_4h_bar_open_ms(now_utc: datetime.datetime) -> int:
    """Return open timestamp (ms) of the most recently CLOSED UTC 4h candle."""
    now_ms = int(now_utc.timestamp() * 1000)
    cur_bar_open_ms = (now_ms // FOUR_H_MS) * FOUR_H_MS
    return cur_bar_open_ms - FOUR_H_MS


def _fetch_one_4h_overlay_series(
    sym: str,
    bar_grid_ms: Tuple[int, ...],
    fetch_oi_and_premium: bool,
) -> Tuple[str, Bar4hOverlaySeries]:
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
        # Bybit intervalTime=4h stamps point-in-time snapshots, so closed 4h candle [B, B + FOUR_H_MS)
        # ends with snapshot B + FOUR_H_MS (aligned with close[B]).
        oi_start = bar_grid_ms[max(0, n - 55)] + FOUR_H_MS
        oi_end = bar_grid_ms[-1] + FOUR_H_MS
        oi_d = _http_get_json(
            f"https://api.bybit.com/v5/market/open-interest?category=linear&symbol={sym}&intervalTime=4h&startTime={oi_start}&endTime={oi_end}&limit=200"
        )
        if isinstance(oi_d, dict) and oi_d.get("retCode") == 0:
            for it in oi_d["result"]["list"]:
                t = (int(it["timestamp"]) // FOUR_H_MS) * FOUR_H_MS
                idx = b_idx.get(t - FOUR_H_MS)
                if idx is not None:
                    oi[idx] = float(it["openInterest"])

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

    return sym, Bar4hOverlaySeries(
        symbol=sym,
        bar_ts_ms=bar_grid_ms,
        high=tuple(high),
        low=tuple(low),
        close=tuple(close),
        turnover_usd=tuple(turnover),
        oi_contracts=tuple(oi),
        premium_close=tuple(prem),
    )


def fetch_4h_breakout_overlay_snapshot(
    now_utc: Optional[datetime.datetime] = None,
    btc_lookback_bars: int = 180,
    alt_lookback_bars: int = 96,
    min_ticker_turn24_usd: float = 3_000_000.0,
    extra_symbols: Sequence[str] = (),
    max_workers: int = 8,
) -> Breakout4hOverlaySnapshot:
    """Fetch strictly closed 4h history for BTCUSDT and liquid pure-crypto altcoins for Sleeve B."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    last_bar_ms = compute_last_closed_4h_bar_open_ms(now)
    btc_grid = tuple(
        last_bar_ms - (btc_lookback_bars - 1 - i) * FOUR_H_MS for i in range(btc_lookback_bars)
    )
    alt_grid = tuple(
        last_bar_ms - (alt_lookback_bars - 1 - i) * FOUR_H_MS for i in range(alt_lookback_bars)
    )

    inst_by_bb, tick_by_bb = _fetch_all_bybit_linear_instruments_and_tickers()
    extra_set = {s.strip().upper() for s in extra_symbols if s and s.strip()}

    alt_syms: list[str] = []
    for sym, it in sorted(inst_by_bb.items()):
        if it.get("contractType") != "LinearPerpetual":
            continue
        if it.get("quoteCoin") != "USDT":
            continue
        if it.get("status") != "Trading":
            continue
        if bool(it.get("isPreListing", False)):
            continue
        sym_type = str(it.get("symbolType") or "").strip().lower()
        if sym_type not in ("", "innovation"):
            continue
        if not is_pure_crypto_symbol(sym) or sym in ("BTCUSDT", "ETHUSDT"):
            continue
        tk = tick_by_bb.get(sym)
        try:
            turn24 = float(tk.get("turnover24h") or 0.0) if tk is not None else 0.0
        except (TypeError, ValueError):
            turn24 = 0.0
        if turn24 >= min_ticker_turn24_usd or sym in extra_set:
            alt_syms.append(sym)

    for sym in sorted(extra_set):
        if sym not in ("BTCUSDT", "ETHUSDT") and sym not in alt_syms and sym in inst_by_bb:
            alt_syms.append(sym)

    _, btc_series = _fetch_one_4h_overlay_series("BTCUSDT", btc_grid, fetch_oi_and_premium=False)

    alt_series: Dict[str, Bar4hOverlaySeries] = {}
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        futs = [
            pool.submit(_fetch_one_4h_overlay_series, sym, alt_grid, True)
            for sym in alt_syms
        ]
        for fut in futs:
            sym, bs = fut.result()
            alt_series[sym] = bs

    bbo_extra = [s for s in sorted(extra_set) if s not in alt_syms and s != "BTCUSDT" and s in inst_by_bb]
    all_syms = ["BTCUSDT", *alt_syms, *bbo_extra]
    id_map = {s: s for s in all_syms}
    instruments, live_bbo = fetch_bybit_instruments_and_bbo(all_syms, id_map)
    captured_at = datetime.datetime.now(tz=datetime.timezone.utc)

    return Breakout4hOverlaySnapshot(
        fetched_at_utc=captured_at,
        last_closed_4h_bar_ms=last_bar_ms,
        btc_series=btc_series,
        alt_series_by_symbol=alt_series,
        live_bbo=live_bbo,
        instruments=instruments,
    )


def fetch_closed_1h_bars_since(
    symbol: str,
    since_ms_inclusive: int,
    now_utc: Optional[datetime.datetime] = None,
) -> Optional[Tuple[Tuple[int, float, float], ...]]:
    """Fetch strictly closed 1h (bar_open_ms, high, low) bars sorted ascending; returns None on HTTP/API failure."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    now_ms = int(now.timestamp() * 1000)
    last_closed_1h_open = ((now_ms // ONE_H_MS) - 1) * ONE_H_MS
    if last_closed_1h_open < since_ms_inclusive:
        return ()
    end_ms = last_closed_1h_open + ONE_H_MS - 1
    kl = _http_get_json(
        f"https://api.bybit.com/v5/market/kline?category=linear&symbol={symbol}&interval=60&start={since_ms_inclusive}&end={end_ms}&limit=200"
    )
    if not isinstance(kl, dict) or kl.get("retCode") != 0:
        return None
    rows: list[Tuple[int, float, float]] = []
    for it in kl["result"]["list"]:
        t = int(it[0])
        if since_ms_inclusive <= t <= last_closed_1h_open:
            rows.append((t, float(it[2]), float(it[3])))
    rows.sort(key=lambda x: x[0])
    return tuple(rows)
