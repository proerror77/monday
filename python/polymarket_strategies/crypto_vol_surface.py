"""Cross-Venue Polymarket Crypto Binary / One-Touch Volatility Surface vs Deribit Options.

SHADOW_ONLY_ZERO_REAL_MONEY — read-only live scanner, parity auditor, and hash-chained tape daemon.

Pricing architecture (zero Black-Scholes skew illusions):
  1. European Digital (`Above $K` at expiry `T`):
     - Uses model-free Breeden-Litzenberger call-spread differentiation directly on Deribit's live
       option chain (`P_RN(S_T > K) = (C(K_lo) - C(K_hi)) / (K_hi - K_lo)`), automatically
       incorporating full Deribit skew (`dSigma/dK`) and kurtosis, time-interpolated across
       bracketing Deribit expiries (`08:00 UTC`).
  2. American One-Touch Barrier (`Hit / Reach / Dip $H` by expiry `T`):
     - Uses reflection-principle barrier pricing anchored to Deribit's strike-and-maturity-matched
       smile IV `sigma(H, T)` with Broadie-Glasserman-Kou (1997) discrete-monitoring continuity
       correction (`beta = 0.5826`, `dt = 1 min` Binance candle resolution).
  3. Cross-Event Structural Parity:
     - Checks `Above(K_low) - Above(K_high)` vs mutually exclusive `Price Bracket [K_low, K_high]`
       and `One-Touch(H) >= Above(H)` monotonicity on live CLOB L2 orderbooks.
  4. Anti-Mirage Execution Accounting:
     - Walks real Polymarket CLOB L2 books for `clip_shares`, computes Polymarket V2 Taker fees
       vs 0% Maker fees, caps conservative Maker EV at structural Mid EV (`maker_ev <= mid_ev`),
       and emits Delta/Vega hedge ratios for optional Bybit/Deribit hedging.
"""

from __future__ import annotations

import datetime
import json
import math
import re
import time
import urllib.parse
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from typing import Any

from python.nba_backtest.settlement import fetch_json_https
from python.nba_backtest.spec import (
    EXECUTION_MODE,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)

CRYPTO_VOL_SURFACE_SCHEMA = "monday.polymarket_crypto_vol_surface.v1"
GAMMA_API_BASE = "https://gamma-api.polymarket.com"
CLOB_API_BASE = "https://clob.polymarket.com"
DERIBIT_API_BASE = "https://www.deribit.com/api/v2/public"
BINANCE_API_BASE = "https://api.binance.com/api/v3"
ALLOWED_CRYPTO_HOSTS = frozenset({
    "gamma-api.polymarket.com",
    "clob.polymarket.com",
    "www.deribit.com",
    "api.binance.com",
})

# Broadie-Glasserman-Kou (1997) discrete barrier monitoring constant: -zeta(1/2) / sqrt(2*pi)
BGK_BETA = 0.582597
ONE_MIN_YEARS = 60.0 / (365.0 * 86400.0)
POLYMARKET_CRYPTO_V2_FEE_RATE = 0.072  # live CLOB crypto_fees_v2 fee_rate (0% Maker)

ABOVE_RE = re.compile(r"above\s+\$([0-9,]+(?:\.[0-9]+)?)", re.IGNORECASE)
REACH_RE = re.compile(r"(?:reach|hit)\s+\$([0-9,]+(?:\.[0-9]+)?)", re.IGNORECASE)
DIP_RE = re.compile(r"dip\s+to\s+\$([0-9,]+(?:\.[0-9]+)?)", re.IGNORECASE)
BETWEEN_RE = re.compile(
    r"between\s+\$([0-9,]+(?:\.[0-9]+)?)\s+and\s+\$([0-9,]+(?:\.[0-9]+)?)",
    re.IGNORECASE,
)


def _norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def _fetch_public_json(url: str, *, timeout_secs: float = 12.0) -> Any:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or parsed.hostname not in ALLOWED_CRYPTO_HOSTS:
        raise ValueError(f"Refusing non-allowlisted URL: {url}")
    return fetch_json_https(url, timeout_secs=timeout_secs)


def _parse_strike(raw: str) -> float:
    return float(raw.replace(",", "").strip())


def _parse_iso_utc(raw: str | None) -> datetime.datetime | None:
    if not raw or not isinstance(raw, str):
        return None
    try:
        s = raw.strip().replace("Z", "+00:00")
        dt = datetime.datetime.fromisoformat(s)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        return dt.astimezone(datetime.timezone.utc)
    except ValueError:
        return None


def _walk_l2_for_shares(
    levels: list[tuple[float, float]],
    target_shares: float,
    *,
    fee_rate: float = 0.0,
) -> dict[str, Any]:
    if target_shares <= 0.0 or not levels:
        return {"fillable": False, "vwap": None, "filled_shares": 0.0, "avg_fee_per_share": None, "total_fee_usd": 0.0}
    rem = float(target_shares)
    cost = 0.0
    filled = 0.0
    total_fee = 0.0
    for px, sz in levels:
        if not (math.isfinite(px) and math.isfinite(sz) and 0.0 < px < 1.0 and sz > 0.0):
            continue
        take = min(rem, sz)
        cost += take * px
        if fee_rate > 0.0:
            total_fee += take * polymarket_v2_taker_fee_per_share(px, fee_rate, 1.0)
        filled += take
        rem -= take
        if rem <= 1e-9:
            break
    return {
        "fillable": rem <= 1e-6 and filled > 0.0,
        "vwap": round(cost / filled, 6) if filled > 0.0 else None,
        "filled_shares": round(filled, 6),
        "avg_fee_per_share": round(total_fee / filled, 8) if filled > 0.0 else None,
        "total_fee_usd": round(total_fee, 8),
    }


def parse_deribit_chain(
    *,
    spot_usd: float,
    summaries: list[dict[str, Any]],
    now_utc: datetime.datetime,
) -> dict[str, Any]:
    """Organize Deribit option book summaries into expiry-indexed USD call curves & smile IVs."""
    expiries: dict[str, dict[str, Any]] = {}
    for row in summaries:
        name = str(row.get("instrument_name") or "")
        parts = name.split("-")
        if len(parts) != 4:
            continue
        exp_code, strike_s, cp = parts[1], parts[2], parts[3]
        if cp not in ("C", "P"):
            continue
        try:
            strike = float(strike_s)
            exp_dt = datetime.datetime.strptime(exp_code, "%d%b%y").replace(
                hour=8, minute=0, second=0, tzinfo=datetime.timezone.utc
            )
        except ValueError:
            continue
        t_years = (exp_dt - now_utc).total_seconds() / (365.0 * 86400.0)
        if t_years <= 1.0 / (365.0 * 24.0):  # skip <1h expiring contracts
            continue
        mark_iv = row.get("mark_iv")
        mark_px = row.get("mark_price")
        und_px = row.get("underlying_price") or spot_usd
        if not (isinstance(mark_iv, (int, float)) and mark_iv > 0.0 and isinstance(mark_px, (int, float)) and mark_px >= 0.0):
            continue
        entry = expiries.setdefault(
            exp_code,
            {
                "exp_code": exp_code,
                "exp_utc": exp_dt.isoformat(),
                "t_years": t_years,
                "forward_usd": float(und_px),
                "calls_usd": {},
                "smile_iv": {},
            },
        )
        iv_dec = float(mark_iv) / 100.0
        if cp == "C":
            entry["calls_usd"][strike] = float(mark_px) * float(und_px)
        # Prefer OTM option for cleaner smile IV (Call for K >= F, Put for K < F)
        is_otm = (cp == "C" and strike >= float(und_px)) or (cp == "P" and strike < float(und_px))
        if is_otm or strike not in entry["smile_iv"]:
            entry["smile_iv"][strike] = iv_dec

    ordered = sorted(expiries.values(), key=lambda e: e["t_years"])
    return {
        "spot_usd": float(spot_usd),
        "now_utc": now_utc.isoformat(),
        "expiries": ordered,
    }


def _smile_iv_at_expiry(exp_obj: dict[str, Any], strike: float) -> float | None:
    smile: dict[float, float] = exp_obj["smile_iv"]
    if not smile:
        return None
    ks = sorted(smile.keys())
    if strike <= ks[0]:
        return smile[ks[0]]
    if strike >= ks[-1]:
        return smile[ks[-1]]
    if strike in smile:
        return smile[strike]
    lo = max(k for k in ks if k < strike)
    hi = min(k for k in ks if k > strike)
    w = (strike - lo) / (hi - lo)
    return smile[lo] * (1.0 - w) + smile[hi] * w


def interpolate_deribit_smile_iv(
    chain: dict[str, Any],
    *,
    strike: float,
    t_years: float,
) -> float | None:
    """Interpolate strike- and maturity-matched Deribit smile IV in total variance (`sigma^2 * T`)."""
    exps = chain.get("expiries") or []
    if not exps or t_years <= 0.0:
        return None
    # Fail-closed if target maturity is wildly outside listed Deribit expiry coverage
    if t_years < exps[0]["t_years"] * 0.25 or t_years > exps[-1]["t_years"] * 1.25:
        return None
    if t_years <= exps[0]["t_years"]:
        return _smile_iv_at_expiry(exps[0], strike)
    if t_years >= exps[-1]["t_years"]:
        return _smile_iv_at_expiry(exps[-1], strike)

    e1 = max((e for e in exps if e["t_years"] <= t_years), key=lambda e: e["t_years"])
    e2 = min((e for e in exps if e["t_years"] >= t_years), key=lambda e: e["t_years"])
    iv1 = _smile_iv_at_expiry(e1, strike)
    iv2 = _smile_iv_at_expiry(e2, strike)
    if iv1 is None or iv2 is None:
        return None
    if abs(e2["t_years"] - e1["t_years"]) <= 1e-12:
        return iv1
    var1 = iv1 * iv1 * e1["t_years"]
    var2 = iv2 * iv2 * e2["t_years"]
    w = (t_years - e1["t_years"]) / (e2["t_years"] - e1["t_years"])
    var_t = var1 * (1.0 - w) + var2 * w
    if var_t <= 0.0:
        return None
    return math.sqrt(var_t / t_years)


def _digital_prob_at_single_expiry(exp_obj: dict[str, Any], strike: float) -> float | None:
    """Estimate smooth local `-dC/dK` at `strike` by linearly interpolating interval slopes at midpoints.

    Each adjacent strike pair `[k_i, k_{i+1}]` defines exact secant survival slope
    `s_i = (C(k_i) - C(k_{i+1})) / (k_{i+1} - k_i)` centered at midpoint `m_i = 0.5*(k_i + k_{i+1})`.
    Interpolating `(m_i, s_i)` at `strike` eliminates grid-crossing discontinuities and stays
    fail-closed (`None`) outside `[m_0, m_{-1}]`.
    """
    calls: dict[float, float] = exp_obj["calls_usd"]
    ks = sorted(calls.keys())
    if len(ks) < 2:
        return None
    mids_slopes: list[tuple[float, float]] = []
    for i in range(len(ks) - 1):
        k1, k2 = ks[i], ks[i + 1]
        if k2 <= k1:
            continue
        s = (calls[k1] - calls[k2]) / (k2 - k1)
        if not math.isfinite(s):
            return None
        mids_slopes.append((0.5 * (k1 + k2), max(0.0, min(1.0, s))))
    if not mids_slopes:
        return None
    if strike < mids_slopes[0][0] or strike > mids_slopes[-1][0]:
        return None
    for i, (m_i, s_i) in enumerate(mids_slopes):
        if abs(strike - m_i) <= 1e-9:
            return s_i
        if i + 1 < len(mids_slopes) and m_i < strike < mids_slopes[i + 1][0]:
            m_next, s_next = mids_slopes[i + 1]
            w = (strike - m_i) / (m_next - m_i)
            return max(0.0, min(1.0, s_i * (1.0 - w) + s_next * w))
    return None


def breeden_litzenberger_digital_prob(
    chain: dict[str, Any],
    *,
    strike: float,
    t_years: float,
) -> float | None:
    """Model-free risk-neutral `P_RN(S_T > strike)` via Deribit call-spread differentiation `-dC/dK`.

    Automatically embeds full Deribit volatility skew `dSigma/dK` and wing curvature. Fails closed
    (`None`) when `t_years` is not bracketed by listed Deribit expiries or strikes.
    """
    exps = chain.get("expiries") or []
    if not exps or t_years <= 0.0:
        return None
    # Require target maturity to lie within [0.5 * first_expiry, last_expiry]
    if t_years < exps[0]["t_years"] * 0.5 or t_years > exps[-1]["t_years"]:
        return None
    # Exact or slightly before first expiry: fall back to skew-adjusted digital at nearest expiry
    if t_years <= exps[0]["t_years"]:
        p0 = _digital_prob_at_single_expiry(exps[0], strike)
        if p0 is None:
            return None
        # Only use direct expiry without interpolation if within 15% of T
        if abs(t_years - exps[0]["t_years"]) / exps[0]["t_years"] <= 0.15:
            return p0
        return None

    e1 = max((e for e in exps if e["t_years"] <= t_years), key=lambda e: e["t_years"])
    e2 = min((e for e in exps if e["t_years"] >= t_years), key=lambda e: e["t_years"])
    p1 = _digital_prob_at_single_expiry(e1, strike)
    p2 = _digital_prob_at_single_expiry(e2, strike)
    if p1 is None or p2 is None:
        return None
    if abs(e2["t_years"] - e1["t_years"]) <= 1e-12:
        return p1
    w = (t_years - e1["t_years"]) / (e2["t_years"] - e1["t_years"])
    return max(0.0, min(1.0, p1 * (1.0 - w) + p2 * w))


def bgk_one_touch_prob(
    *,
    spot: float,
    barrier: float,
    t_years: float,
    sigma: float,
    monitoring_dt_years: float = ONE_MIN_YEARS,
) -> float:
    """One-Touch barrier hit probability with Broadie-Glasserman-Kou discrete-monitoring shift."""
    if not (spot > 0.0 and barrier > 0.0 and t_years > 0.0 and sigma > 0.0):
        return 0.0
    if abs(barrier - spot) / spot <= 1e-9:
        return 1.0
    srt = sigma * math.sqrt(t_years)
    shift = BGK_BETA * sigma * math.sqrt(max(0.0, monitoring_dt_years))
    if barrier > spot:
        # Up-and-in barrier: discrete monitoring makes hitting slightly harder (higher effective barrier)
        h_eff = barrier * math.exp(shift)
        b = math.log(h_eff / spot)
        p = _norm_cdf((-b - 0.5 * sigma * sigma * t_years) / srt) + math.exp(-b) * _norm_cdf(
            (-b + 0.5 * sigma * sigma * t_years) / srt
        )
    else:
        # Down-and-in barrier: discrete monitoring makes dipping slightly harder (lower effective barrier)
        h_eff = barrier * math.exp(-shift)
        b = math.log(spot / h_eff)
        p = _norm_cdf((-b + 0.5 * sigma * sigma * t_years) / srt) + math.exp(b) * _norm_cdf(
            (-b - 0.5 * sigma * sigma * t_years) / srt
        )
    return max(0.0, min(1.0, p))


def invert_one_touch_iv(
    *,
    spot: float,
    barrier: float,
    t_years: float,
    target_prob: float,
    monitoring_dt_years: float = ONE_MIN_YEARS,
) -> float | None:
    if not (0.005 < target_prob < 0.995 and spot > 0.0 and barrier > 0.0 and t_years > 0.0):
        return None
    if abs(barrier - spot) / spot <= 1e-6:
        return None
    lo, hi = 0.05, 3.0
    p_lo = bgk_one_touch_prob(
        spot=spot, barrier=barrier, t_years=t_years, sigma=lo, monitoring_dt_years=monitoring_dt_years
    )
    p_hi = bgk_one_touch_prob(
        spot=spot, barrier=barrier, t_years=t_years, sigma=hi, monitoring_dt_years=monitoring_dt_years
    )
    if not (p_lo - 1e-9 <= target_prob <= p_hi + 1e-9):
        return None
    for _ in range(56):
        mid = 0.5 * (lo + hi)
        if bgk_one_touch_prob(
            spot=spot,
            barrier=barrier,
            t_years=t_years,
            sigma=mid,
            monitoring_dt_years=monitoring_dt_years,
        ) < target_prob:
            lo = mid
        else:
            hi = mid
    sol = 0.5 * (lo + hi)
    p_sol = bgk_one_touch_prob(
        spot=spot, barrier=barrier, t_years=t_years, sigma=sol, monitoring_dt_years=monitoring_dt_years
    )
    if abs(p_sol - target_prob) > 1e-3:
        return None
    return round(sol * 100.0, 2)


def invert_digital_iv(*, spot: float, strike: float, t_years: float, target_prob: float) -> float | None:
    """Invert European digital `N(d2(sigma)) = target_prob` across monotonic branches.

    When `strike > spot`, `d2(sigma) = (ln(S/K) - 0.5*sigma^2*T) / (sigma*sqrt(T))` is
    non-monotonic, peaking at `sigma_star = sqrt(2 * ln(K/S) / T)`. Splitting at `sigma_star`
    isolates both monotonic branches and prefers the lower-volatility physical branch.
    """
    if not (0.005 < target_prob < 0.995 and spot > 0.0 and strike > 0.0 and t_years > 0.0):
        return None
    lo_all, hi_all = 0.05, 3.0

    def _dig(sig: float) -> float:
        d2 = (math.log(spot / strike) - 0.5 * sig * sig * t_years) / (sig * math.sqrt(t_years))
        return _norm_cdf(d2)

    def _bisect(a: float, b: float) -> float | None:
        if b - a <= 1e-9:
            return None
        va, vb = _dig(a), _dig(b)
        if not (min(va, vb) - 1e-12 <= target_prob <= max(va, vb) + 1e-12):
            return None
        inc = vb > va
        lo, hi = a, b
        for _ in range(56):
            mid = 0.5 * (lo + hi)
            val = _dig(mid)
            if (inc and val < target_prob) or ((not inc) and val > target_prob):
                lo = mid
            else:
                hi = mid
        return round(0.5 * (lo + hi) * 100.0, 2)

    if strike > spot:
        sigma_star = math.sqrt(2.0 * math.log(strike / spot) / t_years)
        if lo_all < sigma_star < hi_all:
            # Prefer lower-volatility physical branch [lo_all, sigma_star], then upper branch
            sol = _bisect(lo_all, sigma_star)
            return sol if sol is not None else _bisect(sigma_star, hi_all)
    return _bisect(lo_all, hi_all)


def verify_crypto_vol_tape(tape_path: str | Path) -> tuple[int, str, int]:
    """Fail-closed verify existing `surface_tape.jsonl` JSON syntax, trailing newline, JCS hash chain, and timestamps.

    Returns `(frame_count, last_frame_sha256, last_captured_utc_ms)`. Raises `ValueError` on any corruption.
    """
    p = Path(tape_path)
    if not p.exists() or p.stat().st_size == 0:
        return (0, "0" * 64, -1)
    raw_bytes = p.read_bytes()
    if not raw_bytes.endswith(b"\n"):
        raise ValueError(f"Corrupted tape {p}: truncated tail without trailing newline")
    expected_prev = "0" * 64
    prev_ts = -1
    count = 0
    for line_no, raw in enumerate(raw_bytes.decode("utf-8").splitlines(), start=1):
        ln = raw.strip()
        if not ln:
            raise ValueError(f"Corrupted tape {p} line {line_no}: unexpected blank line")
        rec = json.loads(ln)
        if rec.get("schema_version") != CRYPTO_VOL_SURFACE_SCHEMA:
            raise ValueError(f"Corrupted tape {p} line {line_no}: unexpected schema_version={rec.get('schema_version')}")
        if rec.get("execution_mode") != EXECUTION_MODE:
            raise ValueError(f"Corrupted tape {p} line {line_no}: non-shadow execution_mode={rec.get('execution_mode')}")
        rec_hash = rec.get("frame_sha256")
        if not isinstance(rec_hash, str) or len(rec_hash) != 64:
            raise ValueError(f"Corrupted tape {p} line {line_no}: invalid frame_sha256")
        if rec.get("prev_frame_sha256") != expected_prev:
            raise ValueError(f"Corrupted tape {p} line {line_no}: prev_frame_sha256 chain mismatch")
        body = {k: v for k, v in rec.items() if k != "frame_sha256"}
        recomputed = sha256_jcs_value(body)
        if recomputed != rec_hash:
            raise ValueError(f"Corrupted tape {p} line {line_no}: RFC-8785 JCS SHA-256 mismatch")
        ts = int(rec.get("captured_utc_ms") or 0)
        if ts < prev_ts:
            raise ValueError(f"Corrupted tape {p} line {line_no}: non-monotonic captured_utc_ms")
        prev_ts = ts
        expected_prev = rec_hash
        count += 1
    return (count, expected_prev, prev_ts)


def _extract_verified_window_range(
    res: dict[str, Any],
    *,
    start_ms: int,
    end_ms: int,
    step_ms: int = 3_600_000,
) -> tuple[float, float] | None:
    """Fail-closed validate Deribit TradingView OHLC coverage across `[start_ms, end_ms]`."""
    if not isinstance(res, dict) or res.get("status") != "ok" or end_ms <= start_ms:
        return None
    ticks = res.get("ticks")
    highs = res.get("high")
    lows = res.get("low")
    if not (isinstance(ticks, list) and isinstance(highs, list) and isinstance(lows, list)):
        return None
    n = len(ticks)
    if n == 0 or len(highs) != n or len(lows) != n:
        return None
    parsed_ticks: list[int] = []
    parsed_highs: list[float] = []
    parsed_lows: list[float] = []
    for t_raw, h_raw, l_raw in zip(ticks, highs, lows):
        if not (isinstance(t_raw, (int, float)) and isinstance(h_raw, (int, float)) and isinstance(l_raw, (int, float))):
            return None
        tf, hf, lf = int(t_raw), float(h_raw), float(l_raw)
        if not (math.isfinite(hf) and math.isfinite(lf) and hf >= lf > 0.0):
            return None
        if parsed_ticks and (tf <= parsed_ticks[-1] or (tf - parsed_ticks[-1]) > step_ms):
            return None
        parsed_ticks.append(tf)
        parsed_highs.append(hf)
        parsed_lows.append(lf)
    # Require candle coverage at both boundaries (within one bar resolution)
    if parsed_ticks[0] > start_ms + step_ms or parsed_ticks[-1] < end_ms - step_ms:
        return None
    return (min(parsed_lows), max(parsed_highs))


def _extract_verified_binance_klines_range(
    klines: list[Any],
    *,
    start_ms: int,
    end_ms: int,
    step_ms: int = 3_600_000,
) -> tuple[float, float] | None:
    """Fail-closed validate Binance spot klines OHLC coverage across `[start_ms, end_ms]`."""
    if not isinstance(klines, list) or not klines or end_ms <= start_ms:
        return None
    parsed_ticks: list[int] = []
    parsed_highs: list[float] = []
    parsed_lows: list[float] = []
    for row in klines:
        if not isinstance(row, list) or len(row) < 4:
            return None
        try:
            tf = int(row[0])
            hf = float(row[2])
            lf = float(row[3])
        except (TypeError, ValueError):
            return None
        if not (math.isfinite(hf) and math.isfinite(lf) and hf >= lf > 0.0):
            return None
        if parsed_ticks and (tf <= parsed_ticks[-1] or (tf - parsed_ticks[-1]) > step_ms):
            return None
        parsed_ticks.append(tf)
        parsed_highs.append(hf)
        parsed_lows.append(lf)
    if parsed_ticks[0] > start_ms + step_ms or parsed_ticks[-1] < end_ms - step_ms:
        return None
    return (min(parsed_lows), max(parsed_highs))


def _fetch_binance_window_range(asset: str, start_ms: int, end_ms: int) -> tuple[float, float] | None:
    """Fetch and verify complete `[min_low, max_high]` over `[start_ms, end_ms]` from Binance spot 1h klines."""
    if end_ms <= start_ms:
        return None
    sym = f"{asset.upper()}USDT"
    all_rows: list[Any] = []
    cursor = int(start_ms)
    step_ms = 3_600_000
    for _ in range(10):
        url = (
            f"{BINANCE_API_BASE}/klines?symbol={urllib.parse.quote(sym)}"
            f"&interval=1h&startTime={cursor}&endTime={int(end_ms)}&limit=1000"
        )
        try:
            batch = _fetch_public_json(url, timeout_secs=10.0)
        except Exception:
            return None
        if not isinstance(batch, list) or not batch:
            break
        all_rows.extend(batch)
        last_open = int(batch[-1][0])
        if len(batch) < 1000 or last_open >= end_ms - step_ms:
            break
        cursor = last_open + step_ms
    return _extract_verified_binance_klines_range(all_rows, start_ms=start_ms, end_ms=end_ms, step_ms=step_ms)


def evaluate_crypto_leg_against_deribit(
    *,
    asset: str,
    event_slug: str,
    question: str,
    payoff_type: str,
    strike: float,
    t_years: float,
    chain: dict[str, Any],
    yes_book: dict[str, Any],
    prior_touch_verified_untouched: bool | None = None,
    clip_shares: float = 25.0,
    fee_rate: float = POLYMARKET_CRYPTO_V2_FEE_RATE,
) -> dict[str, Any] | None:
    """Price a single Polymarket BTC/ETH binary or one-touch leg against live Deribit option surface.

    Fail-closed for One-Touch barriers:
      - Requires `prior_touch_verified_untouched=True` (confirming the barrier was NOT already
        hit earlier in the event monitoring window).
      - Rejects already-crossed directional barriers (`one_touch_up` with `strike <= spot` or
        `one_touch_down` with `strike >= spot`).
    """
    spot = float(chain["spot_usd"])
    bb = float(yes_book["best_bid"])
    ba = float(yes_book["best_ask"])
    mid = float(yes_book["mid"])
    if not (0.0 < bb < ba < 1.0):
        return None
    spread_bps = round((ba - bb) * 10_000.0, 1)

    if payoff_type == "one_touch_up":
        if prior_touch_verified_untouched is not True or strike <= spot:
            return None
    elif payoff_type == "one_touch_down":
        if prior_touch_verified_untouched is not True or strike >= spot:
            return None

    smile_iv = interpolate_deribit_smile_iv(chain, strike=strike, t_years=t_years)
    if smile_iv is None:
        return None

    if payoff_type == "european_digital":
        fair_yes = breeden_litzenberger_digital_prob(chain, strike=strike, t_years=t_years)
        if fair_yes is None:
            return None
        poly_iv_pct = invert_digital_iv(spot=spot, strike=strike, t_years=t_years, target_prob=mid)
        # Approximate digital delta & vega via small perturbations around smile IV
        d2_up = (math.log(spot * 1.01 / strike) - 0.5 * smile_iv * smile_iv * t_years) / (smile_iv * math.sqrt(t_years))
        d2_dn = (math.log(spot * 0.99 / strike) - 0.5 * smile_iv * smile_iv * t_years) / (smile_iv * math.sqrt(t_years))
        delta_per_1pct = round(0.5 * (_norm_cdf(d2_up) - _norm_cdf(d2_dn)), 4)
        sig_up = smile_iv + 0.01
        d2_v1 = (math.log(spot / strike) - 0.5 * sig_up * sig_up * t_years) / (sig_up * math.sqrt(t_years))
        d2_v0 = (math.log(spot / strike) - 0.5 * smile_iv * smile_iv * t_years) / (smile_iv * math.sqrt(t_years))
        vega_bps_per_vol_pt = round((_norm_cdf(d2_v1) - _norm_cdf(d2_v0)) * 10_000.0, 2)
        pricing_method = "deribit_model_free_breeden_litzenberger"
    elif payoff_type in ("one_touch_up", "one_touch_down"):
        fair_yes = bgk_one_touch_prob(spot=spot, barrier=strike, t_years=t_years, sigma=smile_iv)
        poly_iv_pct = invert_one_touch_iv(spot=spot, barrier=strike, t_years=t_years, target_prob=mid)
        p_up = bgk_one_touch_prob(spot=spot * 1.01, barrier=strike, t_years=t_years, sigma=smile_iv)
        p_dn = bgk_one_touch_prob(spot=spot * 0.99, barrier=strike, t_years=t_years, sigma=smile_iv)
        delta_per_1pct = round(0.5 * (p_up - p_dn), 4)
        p_v1 = bgk_one_touch_prob(spot=spot, barrier=strike, t_years=t_years, sigma=smile_iv + 0.01)
        vega_bps_per_vol_pt = round((p_v1 - fair_yes) * 10_000.0, 2)
        pricing_method = "deribit_smile_bgk_one_touch"
    else:
        return None

    # Determine optimal side (BUY_YES if fair_yes > mid else BUY_NO) with per-level nonlinear V2 fee accumulation
    if fair_yes >= mid:
        side = "BUY_YES"
        mid_edge_bps = round((fair_yes - mid) * 10_000.0, 2)
        raw_maker_edge_bps = (fair_yes - bb) * 10_000.0
        maker_quote_px = bb
        walk = _walk_l2_for_shares(yes_book["asks"], clip_shares, fee_rate=fee_rate)
        if walk["fillable"] and walk["vwap"] is not None and walk["avg_fee_per_share"] is not None:
            taker_edge_bps = round((fair_yes - walk["vwap"] - walk["avg_fee_per_share"]) * 10_000.0, 2)
        else:
            taker_edge_bps = None
    else:
        side = "BUY_NO"
        fair_no = 1.0 - fair_yes
        no_mid = 1.0 - mid
        no_best_bid = round(1.0 - ba, 6)
        mid_edge_bps = round((fair_no - no_mid) * 10_000.0, 2)
        raw_maker_edge_bps = (fair_no - no_best_bid) * 10_000.0
        maker_quote_px = no_best_bid
        # Buying NO on CLOB is economically equivalent to selling YES into YES bids
        no_asks = [(round(1.0 - px, 6), sz) for px, sz in yes_book["bids"]]
        no_asks.sort(key=lambda x: x[0])
        walk = _walk_l2_for_shares(no_asks, clip_shares, fee_rate=fee_rate)
        if walk["fillable"] and walk["vwap"] is not None and walk["avg_fee_per_share"] is not None:
            taker_edge_bps = round((fair_no - walk["vwap"] - walk["avg_fee_per_share"]) * 10_000.0, 2)
        else:
            taker_edge_bps = None

    # Anti-spread-mirage bound: conservative Maker edge never exceeds structural midpoint edge
    maker_edge_bps = round(min(mid_edge_bps, raw_maker_edge_bps), 2)
    deribit_iv_pct = round(smile_iv * 100.0, 2)
    vol_spread_pts = round(poly_iv_pct - deribit_iv_pct, 2) if poly_iv_pct is not None else None
    moneyness_pct = round((strike - spot) / spot * 100.0, 2)

    if spread_bps > 300.0:
        verdict = "NO_TRADE_WIDE_SPREAD"
    elif taker_edge_bps is not None and taker_edge_bps >= 50.0:
        verdict = f"TAKER_{side}_CANDIDATE"
    elif maker_edge_bps >= 100.0:
        if payoff_type.startswith("one_touch") and side == "BUY_NO" and abs(moneyness_pct) >= 5.0:
            verdict = "MAKER_SELL_LOTTERY_WING_CANDIDATE"
        elif side == "BUY_YES" and abs(moneyness_pct) <= 4.0:
            verdict = "MAKER_BUY_ATM_GAMMA_CANDIDATE"
        else:
            verdict = f"MAKER_{side}_CANDIDATE"
    else:
        verdict = "NO_TRADE_EFFICIENT_SURFACE"

    return {
        "asset": asset,
        "event_slug": event_slug,
        "question": question,
        "payoff_type": payoff_type,
        "pricing_method": pricing_method,
        "strike_usd": strike,
        "spot_usd": round(spot, 2),
        "moneyness_pct": moneyness_pct,
        "hours_to_expiry": round(t_years * 365.0 * 24.0, 2),
        "yes_bid_ask": [bb, ba],
        "yes_mid": mid,
        "spread_bps": spread_bps,
        "deribit_fair_yes": round(fair_yes, 4),
        "deribit_smile_iv_pct": deribit_iv_pct,
        "poly_implied_iv_pct": poly_iv_pct,
        "vol_spread_pts": vol_spread_pts,
        "delta_per_1pct_spot": delta_per_1pct,
        "vega_bps_per_vol_pt": vega_bps_per_vol_pt,
        "recommended_side": side,
        "maker_quote_px": round(maker_quote_px, 4),
        "mid_edge_bps": mid_edge_bps,
        "maker_edge_bps": maker_edge_bps,
        "taker_edge_bps": taker_edge_bps,
        "measure_note": "deribit_risk_neutral_q_requires_cross_venue_hedge_for_downside_vrp",
        "executable": False,
        "verdict": verdict,
    }


def detect_cross_event_parity_violations(
    *,
    above_legs: list[dict[str, Any]],
    bracket_legs: list[dict[str, Any]],
    touch_legs: list[dict[str, Any]],
    clip_shares: float = 25.0,
) -> list[dict[str, Any]]:
    """Detect structural cross-event parity / monotonicity violations on the same underlying & date."""
    violations: list[dict[str, Any]] = []
    # 1. Bracket [K1, K2] vs Above(K1) - Above(K2) matched on exact expiry timestamp `end_ts`
    above_by_key: dict[tuple[str, int, float], list[dict[str, Any]]] = {}
    for r in above_legs:
        k = (r["asset"], int(round(r["end_ts"])), float(r["strike"]))
        above_by_key.setdefault(k, []).append(r)
    for br in bracket_legs:
        k1, k2 = float(br["strike_lo"]), float(br["strike_hi"])
        exp_sec = int(round(br["end_ts"]))
        a1_list = above_by_key.get((br["asset"], exp_sec, k1)) or []
        a2_list = above_by_key.get((br["asset"], exp_sec, k2)) or []
        if len(a1_list) != 1 or len(a2_list) != 1:
            continue
        a1, a2 = a1_list[0], a2_list[0]
        implied_bracket_mid = a1["yes_book"]["mid"] - a2["yes_book"]["mid"]
        actual_bracket_mid = br["yes_book"]["mid"]
        dislocation_bps = round((actual_bracket_mid - implied_bracket_mid) * 10_000.0, 1)
        if abs(dislocation_bps) >= 50.0:
            violations.append({
                "parity_type": "bracket_vs_digital_call_spread",
                "asset": br["asset"],
                "end_ts": exp_sec,
                "end_date_day": br["end_date_day"],
                "strikes": [k1, k2],
                "bracket_mid": actual_bracket_mid,
                "digital_spread_mid": round(implied_bracket_mid, 4),
                "dislocation_bps": dislocation_bps,
                "executable": False,
            })

    # 2. One-Touch(H) >= Above(H) ONLY when the One-Touch monitoring window covers Above's expiry (`start_ts <= above.end_ts <= end_ts`)
    for ab in above_legs:
        for tc in touch_legs:
            if tc["asset"] != ab["asset"] or abs(tc["strike"] - ab["strike"]) > 1e-6:
                continue
            if tc["payoff_type"] != "one_touch_up":
                continue
            tc_start = tc.get("start_ts")
            if tc_start is None or tc_start > ab["end_ts"] or tc["end_ts"] < ab["end_ts"]:
                continue
            # Strictly P(max S_t >= H) >= P(S_T > H)
            viol_mid_bps = round((ab["yes_book"]["mid"] - tc["yes_book"]["mid"]) * 10_000.0, 1)
            # Executable check: Buy Touch YES at ask + Buy Above NO at (1 - above_bid) < 1.0
            cost_ask = tc["yes_book"]["best_ask"] + (1.0 - ab["yes_book"]["best_bid"])
            arb_gross_bps = round((1.0 - cost_ask) * 10_000.0, 1)
            if viol_mid_bps >= 30.0 or arb_gross_bps > 0.0:
                violations.append({
                    "parity_type": "one_touch_below_european_digital",
                    "asset": ab["asset"],
                    "strike_usd": ab["strike"],
                    "above_mid": ab["yes_book"]["mid"],
                    "touch_mid": tc["yes_book"]["mid"],
                    "violation_mid_bps": viol_mid_bps,
                    "gross_arb_bps": arb_gross_bps,
                    "executable": False,
                })

    violations.sort(key=lambda x: abs(x.get("dislocation_bps") or x.get("violation_mid_bps") or 0.0), reverse=True)
    return violations


def _fetch_clob_book(token_id: str, clob_base: str = CLOB_API_BASE) -> dict[str, Any] | None:
    try:
        bk = _fetch_public_json(f"{clob_base}/book?token_id={urllib.parse.quote(str(token_id))}", timeout_secs=8.0)
    except Exception:
        return None
    bids = sorted(
        [(float(b["price"]), float(b["size"])) for b in bk.get("bids", []) if float(b.get("size", 0)) > 0],
        key=lambda x: x[0],
        reverse=True,
    )
    asks = sorted(
        [(float(a["price"]), float(a["size"])) for a in bk.get("asks", []) if float(a.get("size", 0)) > 0],
        key=lambda x: x[0],
    )
    if not bids or not asks:
        return None
    bb, ba = bids[0][0], asks[0][0]
    if not (0.0 < bb < ba < 1.0):
        return None
    return {
        "bids": bids[:8],
        "asks": asks[:8],
        "best_bid": bb,
        "best_ask": ba,
        "mid": round(0.5 * (bb + ba), 6),
    }


def scan_live_crypto_vol_surface(
    *,
    assets: tuple[str, ...] = ("BTC", "ETH"),
    clip_shares: float = 25.0,
    max_workers: int = 12,
) -> dict[str, Any]:
    """Scan live Polymarket BTC/ETH digital & one-touch markets against Deribit live option chains."""
    now_utc = datetime.datetime.now(datetime.timezone.utc)
    chains: dict[str, dict[str, Any]] = {}
    for asset in assets:
        idx_name = f"{asset.lower()}_usd"
        idx_resp = _fetch_public_json(f"{DERIBIT_API_BASE}/get_index_price?index_name={idx_name}")
        spot = float(idx_resp["result"]["index_price"])
        opt_resp = _fetch_public_json(
            f"{DERIBIT_API_BASE}/get_book_summary_by_currency?currency={asset}&kind=option"
        )
        chains[asset] = parse_deribit_chain(
            spot_usd=spot,
            summaries=opt_resp.get("result") or [],
            now_utc=now_utc,
        )

    # Discover active high-volume Polymarket crypto price events
    tag_map = {"BTC": "bitcoin", "ETH": "ethereum"}
    raw_legs: list[dict[str, Any]] = []
    bracket_raw: list[dict[str, Any]] = []
    seen_tids: set[str] = set()

    for asset in assets:
        tag = tag_map.get(asset, asset.lower())
        evs = _fetch_public_json(
            f"{GAMMA_API_BASE}/events?active=true&closed=false&tag_slug={tag}&limit=25&order=volume24hr&ascending=false"
        )
        spot = chains[asset]["spot_usd"]
        for ev in evs if isinstance(evs, list) else []:
            slug = str(ev.get("slug") or "")
            ev_end = _parse_iso_utc(ev.get("endDate"))
            for m in ev.get("markets") or []:
                if not m.get("active") or m.get("closed"):
                    continue
                q = str(m.get("question") or "")
                m_end = _parse_iso_utc(m.get("endDate")) or ev_end
                if m_end is None:
                    continue
                t_years = (m_end - now_utc).total_seconds() / (365.0 * 86400.0)
                if t_years <= 0.0002 or t_years > 0.35:  # skip <2h or >4m leaps
                    continue
                try:
                    tids = json.loads(m.get("clobTokenIds") or "[]")
                    prices = json.loads(m.get("outcomePrices") or "[]")
                except (TypeError, ValueError):
                    continue
                if len(tids) < 1 or len(prices) < 1:
                    continue
                p_est = float(prices[0])
                if not (0.015 <= p_est <= 0.985):
                    continue
                tid = str(tids[0])
                end_day = m_end.strftime("%Y-%m-%d")
                m_bet = BETWEEN_RE.search(q)
                if m_bet:
                    k1, k2 = _parse_strike(m_bet.group(1)), _parse_strike(m_bet.group(2))
                    if k2 > k1 and 0.5 * spot <= k1 <= 2.0 * spot:
                        seen_tids.add(tid)
                        bracket_raw.append({
                            "asset": asset,
                            "event_slug": slug,
                            "question": q,
                            "token_id": tid,
                            "strike_lo": k1,
                            "strike_hi": k2,
                            "end_date_day": end_day,
                            "end_ts": m_end.timestamp(),
                        })
                    continue

                payoff_type = None
                strike = None
                if (m_ab := ABOVE_RE.search(q)):
                    payoff_type = "european_digital"
                    strike = _parse_strike(m_ab.group(1))
                elif (m_re := REACH_RE.search(q)):
                    strike = _parse_strike(m_re.group(1))
                    payoff_type = "one_touch_up"
                elif (m_dp := DIP_RE.search(q)):
                    strike = _parse_strike(m_dp.group(1))
                    payoff_type = "one_touch_down"
                if payoff_type is None or strike is None or not (0.4 * spot <= strike <= 2.5 * spot):
                    continue
                m_start = _parse_iso_utc(m.get("startDate")) or _parse_iso_utc(ev.get("startDate"))
                res_text = f"{m.get('resolutionSource') or ''} {m.get('description') or ''} {ev.get('description') or ''}".lower()
                is_binance_settled = "binance" in res_text
                seen_tids.add(tid)
                raw_legs.append({
                    "asset": asset,
                    "event_slug": slug,
                    "question": q,
                    "token_id": tid,
                    "payoff_type": payoff_type,
                    "strike": strike,
                    "t_years": t_years,
                    "start_ts": m_start.timestamp() if m_start else None,
                    "binance_settled": is_binance_settled,
                    "end_date_day": end_day,
                    "end_ts": m_end.timestamp(),
                })

    # Verify prior-touch status strictly against the contract's settlement venue (Binance spot klines);
    # skip forward-starting contracts (`start_ts > now_ts`) and non-Binance / unverified windows fail-closed.
    now_ms = int(now_utc.timestamp() * 1000)
    window_ranges: dict[tuple[str, int], tuple[float, float] | None] = {}
    for leg in raw_legs:
        if not leg["payoff_type"].startswith("one_touch"):
            continue
        if not leg.get("binance_settled"):
            continue
        st_ts = leg.get("start_ts")
        if st_ts is None:
            continue
        st_ms = int(st_ts * 1000)
        if st_ms > now_ms:
            continue  # Skip forward-starting barrier contracts not yet in monitoring window
        key = (leg["asset"], st_ms)
        if key not in window_ranges:
            window_ranges[key] = _fetch_binance_window_range(leg["asset"], st_ms, now_ms)

    books: dict[str, dict[str, Any]] = {}
    with ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = {pool.submit(_fetch_clob_book, tid): tid for tid in seen_tids}
        for fut in as_completed(futs):
            tid = futs[fut]
            bk = fut.result()
            if bk is not None:
                books[tid] = bk

    evaluated: list[dict[str, Any]] = []
    legs_l2: list[dict[str, Any]] = []
    above_enriched: list[dict[str, Any]] = []
    touch_enriched: list[dict[str, Any]] = []
    bracket_enriched: list[dict[str, Any]] = []

    for leg in raw_legs:
        bk = books.get(leg["token_id"])
        if bk is None:
            continue
        enriched_leg = {**leg, "yes_book": bk}
        if leg["payoff_type"] == "european_digital":
            above_enriched.append(enriched_leg)
        else:
            touch_enriched.append(enriched_leg)
        prior_untouched: bool | None = None
        if leg["payoff_type"].startswith("one_touch"):
            st_ts = leg.get("start_ts")
            st_ms = int(st_ts * 1000) if st_ts is not None else None
            rng = (
                window_ranges.get((leg["asset"], st_ms))
                if (leg.get("binance_settled") and st_ms is not None and st_ms <= now_ms)
                else None
            )
            if rng is not None:
                obs_low, obs_high = rng
                if leg["payoff_type"] == "one_touch_up":
                    prior_untouched = bool(leg["strike"] > obs_high)
                else:
                    prior_untouched = bool(leg["strike"] < obs_low)
        res = evaluate_crypto_leg_against_deribit(
            asset=leg["asset"],
            event_slug=leg["event_slug"],
            question=leg["question"],
            payoff_type=leg["payoff_type"],
            strike=leg["strike"],
            t_years=leg["t_years"],
            chain=chains[leg["asset"]],
            yes_book=bk,
            prior_touch_verified_untouched=prior_untouched,
            clip_shares=clip_shares,
        )
        if res is not None:
            evaluated.append(res)
            legs_l2.append({
                "token_id": leg["token_id"],
                "asset": leg["asset"],
                "event_slug": leg["event_slug"],
                "payoff_type": leg["payoff_type"],
                "strike_usd": leg["strike"],
                "end_ts": int(round(leg["end_ts"])),
                "deribit_fair_yes": res["deribit_fair_yes"],
                "recommended_side": res["recommended_side"],
                "mid_edge_bps": res["mid_edge_bps"],
                "maker_edge_bps": res["maker_edge_bps"],
                "spread_bps": res["spread_bps"],
                "verdict": res["verdict"],
                "bids": [[px, sz] for px, sz in bk["bids"][:4]],
                "asks": [[px, sz] for px, sz in bk["asks"][:4]],
            })

    for br in bracket_raw:
        bk = books.get(br["token_id"])
        if bk is not None:
            bracket_enriched.append({**br, "yes_book": bk})

    parity_violations = detect_cross_event_parity_violations(
        above_legs=above_enriched,
        bracket_legs=bracket_enriched,
        touch_legs=touch_enriched,
        clip_shares=clip_shares,
    )

    evaluated.sort(key=lambda r: r["maker_edge_bps"], reverse=True)
    legs_l2.sort(key=lambda r: r["token_id"])
    summary = {
        "assets": {a: {"spot_usd": round(chains[a]["spot_usd"], 2), "deribit_expiries": len(chains[a]["expiries"])} for a in assets},
        "l2_books_fetched": len(books),
        "legs_evaluated": len(evaluated),
        "taker_candidates": sum(1 for r in evaluated if r["verdict"].startswith("TAKER_")),
        "maker_sell_lottery_wing_candidates": sum(1 for r in evaluated if r["verdict"] == "MAKER_SELL_LOTTERY_WING_CANDIDATE"),
        "maker_buy_atm_gamma_candidates": sum(1 for r in evaluated if r["verdict"] == "MAKER_BUY_ATM_GAMMA_CANDIDATE"),
        "maker_other_candidates": sum(1 for r in evaluated if r["verdict"] in ("MAKER_BUY_YES_CANDIDATE", "MAKER_BUY_NO_CANDIDATE")),
        "efficient_legs": sum(1 for r in evaluated if r["verdict"] == "NO_TRADE_EFFICIENT_SURFACE"),
        "parity_violations_count": len(parity_violations),
    }
    return {
        "schema_version": CRYPTO_VOL_SURFACE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "captured_utc_ms": int(now_utc.timestamp() * 1000),
        "captured_iso": now_utc.isoformat(),
        "summary": summary,
        "parity_violations": parity_violations[:20],
        "top_opportunities": evaluated[:25],
        "legs_l2": legs_l2,
    }


def run_crypto_vol_surface_daemon(
    *,
    state_dir: str | Path,
    status_json: str | Path | None = None,
    assets: tuple[str, ...] = ("BTC", "ETH"),
    interval_secs: int = 60,
    shock_interval_secs: int = 10,
    shock_hold_secs: int = 300,
    spot_shock_bps: float = 35.0,
    edge_shock_bps: float = 250.0,
    max_tape_bytes: int = 250 * 1024 * 1024,
    max_cycles: int | None = None,
) -> dict[str, Any]:
    """Read-only hash-chained L2 + Deribit surface recorder with shock-window acceleration & log rotation."""
    sdir = Path(state_dir)
    sdir.mkdir(parents=True, exist_ok=True)
    tape_path = sdir / "surface_tape.jsonl"
    status_path = Path(status_json) if status_json else (sdir / "status.json")

    # Fail-closed integrity verification of any existing tape before appending new frames
    try:
        _, prev_hash, prev_ts = verify_crypto_vol_tape(tape_path)
    except Exception as exc:
        err_status = {
            "ok": False,
            "execution_mode": EXECUTION_MODE,
            "executable": False,
            "schema_version": CRYPTO_VOL_SURFACE_SCHEMA,
            "cycle_count": 0,
            "error_count": 1,
            "last_error": f"tape_integrity_failed:{exc}",
            "updated_iso": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        }
        tmp_st = status_path.with_suffix(".tmp")
        tmp_st.write_text(json.dumps(err_status, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        tmp_st.replace(status_path)
        raise ValueError(f"Refusing to append to corrupted tape {tape_path}: {exc}") from exc

    last_spots: dict[str, float] = {}
    shock_until_ms = 0
    cycle = 0
    errors = 0
    last_err: str | None = None

    while True:
        cycle += 1
        now_ms = int(time.time() * 1000)
        try:
            scan = scan_live_crypto_vol_surface(assets=assets)
            # Detect spot jump or large Deribit-vs-Polymarket dislocation shock
            max_spot_move_bps = 0.0
            for a, info in scan["summary"]["assets"].items():
                sp = float(info["spot_usd"])
                if a in last_spots and last_spots[a] > 0:
                    mv = abs(sp - last_spots[a]) / last_spots[a] * 10_000.0
                    max_spot_move_bps = max(max_spot_move_bps, mv)
                last_spots[a] = sp
            top_edge_bps = max((r["maker_edge_bps"] for r in scan["top_opportunities"]), default=0.0)
            fresh_shock = (max_spot_move_bps >= spot_shock_bps) or (top_edge_bps >= edge_shock_bps)
            if fresh_shock:
                shock_until_ms = max(shock_until_ms, now_ms + int(shock_hold_secs * 1000))
            in_shock = now_ms <= shock_until_ms
            next_sleep = shock_interval_secs if in_shock else interval_secs

            # Rotate tape cleanly before exceeding max_tape_bytes (prevents unbounded GCP disk growth)
            if tape_path.exists() and tape_path.stat().st_size >= max_tape_bytes:
                rot = sdir / f"surface_tape.{int(time.time())}.jsonl"
                tape_path.rename(rot)
                prev_hash = "0" * 64
                prev_ts = -1

            cap_ms = int(scan["captured_utc_ms"])
            if cap_ms < prev_ts:
                raise ValueError(f"non_monotonic_timestamp:{cap_ms}<{prev_ts}")

            frame_body = {
                "schema_version": CRYPTO_VOL_SURFACE_SCHEMA,
                "execution_mode": EXECUTION_MODE,
                "executable": False,
                "captured_utc_ms": cap_ms,
                "prev_frame_sha256": prev_hash,
                "cadence_regime": "shock_fast" if in_shock else "calm",
                "max_spot_move_bps": round(max_spot_move_bps, 2),
                "top_maker_edge_bps": round(top_edge_bps, 2),
                "summary": scan["summary"],
                "parity_violations": scan["parity_violations"][:10],
                "top_opportunities": scan["top_opportunities"][:15],
                "legs_l2": scan.get("legs_l2") or [],
            }
            frame_hash = sha256_jcs_value(frame_body)
            frame = {**frame_body, "frame_sha256": frame_hash}
            with tape_path.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(frame, separators=(",", ":"), sort_keys=True) + "\n")
            prev_hash = frame_hash
            prev_ts = cap_ms

            status = {
                "ok": True,
                "execution_mode": EXECUTION_MODE,
                "executable": False,
                "schema_version": CRYPTO_VOL_SURFACE_SCHEMA,
                "cycle_count": cycle,
                "error_count": errors,
                "last_error": last_err,
                "cadence_regime": frame_body["cadence_regime"],
                "next_interval_secs": next_sleep,
                "latest_frame_sha256": frame_hash,
                "summary": scan["summary"],
                "updated_iso": scan["captured_iso"],
            }
            tmp_st = status_path.with_suffix(".tmp")
            tmp_st.write_text(json.dumps(status, indent=2, sort_keys=True) + "\n", encoding="utf-8")
            tmp_st.replace(status_path)
        except Exception as exc:
            errors += 1
            last_err = str(exc)
            next_sleep = interval_secs
            status = {
                "ok": False,
                "execution_mode": EXECUTION_MODE,
                "executable": False,
                "cycle_count": cycle,
                "error_count": errors,
                "last_error": last_err,
                "updated_iso": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            }
            tmp_st = status_path.with_suffix(".tmp")
            tmp_st.write_text(json.dumps(status, indent=2, sort_keys=True) + "\n", encoding="utf-8")
            tmp_st.replace(status_path)

        if max_cycles is not None and cycle >= max_cycles:
            return status
        time.sleep(next_sleep)
