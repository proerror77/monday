"""Strictly causal 4h Engine 3A (E2b) demon-coin spot-led coin-OI breakout signal engine."""

from __future__ import annotations

import datetime
import math
from dataclasses import dataclass
from typing import Collection, List, Mapping, Optional, Sequence, Tuple

from .spec import (
    RiskLimits,
    StrategyProfile,
    is_eligible_altcoin_symbol,
    params_for_profile,
    risk_limits_for_profile,
)


@dataclass(frozen=True)
class Bar4hSeries:
    """Aligned closed UTC 4h bar arrays for a single Bybit linear perpetual symbol."""

    symbol: str
    bar_ts_ms: Tuple[int, ...]
    high: Tuple[float, ...]
    low: Tuple[float, ...]
    close: Tuple[float, ...]
    turnover_usd: Tuple[float, ...]
    oi_contracts: Tuple[float, ...]
    premium_close: Tuple[float, ...]


@dataclass(frozen=True)
class BreakoutCandidate:
    """One strictly causal 4h breakout candidate passing all E2b filters."""

    symbol: str
    close: float
    prior_14d_high: float
    breakout_bps: float
    oi_chg_7d_coin: float
    oi_usd: float
    turn_24h_usd: float
    prem_24h_bps: float


@dataclass(frozen=True)
class ScanEvaluation:
    """Deterministic output of one closed 4h breakout scan."""

    bar_ts_ms: int
    bar_close_utc: str
    btc_close: float
    btc_ema20d: float
    btc_regime_ok: bool
    eligible_symbol_count: int
    candidates: Tuple[BreakoutCandidate, ...]


def _is_pos_finite(v: float) -> bool:
    return math.isfinite(v) and v > 0.0


def compute_ema(values: Sequence[float], span: int) -> Optional[float]:
    """Compute causal exponential moving average matching pandas ewm(span=span, adjust=False)."""
    if span < 1 or len(values) < span:
        return None
    alpha = 2.0 / (span + 1.0)
    ema: Optional[float] = None
    valid_count = 0
    for v in values:
        if not math.isfinite(v):
            continue
        valid_count += 1
        if ema is None:
            ema = float(v)
        else:
            ema = alpha * float(v) + (1.0 - alpha) * ema
    if valid_count < span or ema is None or not math.isfinite(ema):
        return None
    return ema


def evaluate_4h_breakout_scan(
    btc_series: Bar4hSeries,
    alt_series_by_symbol: Mapping[str, Bar4hSeries],
    profile: StrategyProfile,
    expected_bar_ts_ms: Optional[int] = None,
    held_symbols: Collection[str] = (),
    cooldown_symbols: Collection[str] = (),
    tradable_symbols: Optional[Collection[str]] = None,
    limits: Optional[RiskLimits] = None,
) -> ScanEvaluation:
    """Evaluate strictly closed 4h bars for Engine 3A (E2b) breakout longs.

    Fails closed (ValueError) if BTC regime history is incomplete/misaligned or liquid alt
    universe count falls below `limits.min_valid_universe_symbols`.
    """
    params = params_for_profile(profile)
    eff_limits = limits if limits is not None else risk_limits_for_profile(profile)

    if not btc_series.bar_ts_ms or len(btc_series.close) < params.btc_ema_bars:
        raise ValueError(
            f"fail-closed: BTCUSDT 4h history has {len(btc_series.close)} bars < required {params.btc_ema_bars}"
        )
    bar_ts_ms = btc_series.bar_ts_ms[-1]
    if expected_bar_ts_ms is not None and bar_ts_ms != expected_bar_ts_ms:
        raise ValueError(
            f"fail-closed: BTCUSDT last closed 4h bar {bar_ts_ms} != expected {expected_bar_ts_ms}"
        )
    btc_close = btc_series.close[-1]
    if not _is_pos_finite(btc_close):
        raise ValueError(f"fail-closed: non-positive BTCUSDT close {btc_close}")
    btc_ema = compute_ema(btc_series.close, params.btc_ema_bars)
    if btc_ema is None or not _is_pos_finite(btc_ema):
        raise ValueError("fail-closed: unable to compute BTCUSDT 20d EMA on 4h bars")
    btc_regime_ok = btc_close > btc_ema

    bar_close_ms = bar_ts_ms + params.bar_interval_hours * 3_600_000
    bar_close_utc = datetime.datetime.fromtimestamp(
        bar_close_ms / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%dT%H:%M:%SZ")

    held_set = {s.upper() for s in held_symbols}
    cd_set = {s.upper() for s in cooldown_symbols}
    allowed_set = {s.upper() for s in tradable_symbols} if tradable_symbols is not None else None

    eligible_count = 0
    candidates: List[BreakoutCandidate] = []
    bars_24h = max(1, 24 // params.bar_interval_hours)  # 6 bars
    bars_7d = max(1, (7 * 24) // params.bar_interval_hours)  # 42 bars
    need_breakout_bars = params.breakout_lookback_bars + 1  # 85 bars (84 prior + current)

    for sym, ds in sorted(alt_series_by_symbol.items()):
        s_up = sym.upper()
        if not is_eligible_altcoin_symbol(s_up):
            continue
        n = len(ds.close)
        if n == 0 or len(ds.bar_ts_ms) != n:
            continue
        if ds.bar_ts_ms[-1] != bar_ts_ms:
            continue

        # Count finite valid closed bars for age >= 7d check
        valid_close_bars = sum(1 for c in ds.close if _is_pos_finite(c))
        if valid_close_bars < params.min_listing_bars:
            continue
        c_now = ds.close[-1]
        if not _is_pos_finite(c_now):
            continue
        if len(ds.turnover_usd) != n or len(ds.oi_contracts) != n or len(ds.premium_close) != n:
            continue
        if n < bars_24h:
            continue
        t_slice = ds.turnover_usd[-bars_24h:]
        if any(not math.isfinite(x) or x < 0.0 for x in t_slice):
            continue
        turn_24h = sum(t_slice)
        oi_now = ds.oi_contracts[-1]
        if not _is_pos_finite(oi_now):
            continue
        oi_usd = oi_now * c_now
        if turn_24h < params.min_turn_24h_usd or oi_usd < params.min_oi_usd:
            continue

        eligible_count += 1

        if not btc_regime_ok:
            continue
        if s_up in held_set or s_up in cd_set:
            continue
        if allowed_set is not None and s_up not in allowed_set:
            continue
        if n < max(need_breakout_bars, bars_7d + 1):
            continue

        oi_prev7 = ds.oi_contracts[-1 - bars_7d]
        if not _is_pos_finite(oi_prev7):
            continue
        oi_chg_7d = oi_now / oi_prev7 - 1.0
        if oi_chg_7d < params.min_coin_oi_chg_7d:
            continue

        prem_slice = ds.premium_close[-bars_24h:]
        if any(not math.isfinite(p) for p in prem_slice):
            continue
        prem_24h_bps = (sum(prem_slice) / len(prem_slice)) * 10_000.0
        if prem_24h_bps > params.max_prem_24h_bps:
            continue

        prior_highs = ds.high[-need_breakout_bars:-1]
        if any(not _is_pos_finite(h) for h in prior_highs):
            continue
        prior_14d_high = max(prior_highs)
        if c_now <= prior_14d_high:
            continue

        breakout_bps = (c_now / prior_14d_high - 1.0) * 10_000.0
        candidates.append(
            BreakoutCandidate(
                symbol=s_up,
                close=c_now,
                prior_14d_high=prior_14d_high,
                breakout_bps=breakout_bps,
                oi_chg_7d_coin=oi_chg_7d,
                oi_usd=oi_usd,
                turn_24h_usd=turn_24h,
                prem_24h_bps=prem_24h_bps,
            )
        )

    if eligible_count < eff_limits.min_valid_universe_symbols:
        raise ValueError(
            f"fail-closed: liquid altcoin universe {eligible_count} < min {eff_limits.min_valid_universe_symbols}"
        )

    candidates.sort(key=lambda c: (-c.oi_chg_7d_coin, c.symbol))
    return ScanEvaluation(
        bar_ts_ms=bar_ts_ms,
        bar_close_utc=bar_close_utc,
        btc_close=btc_close,
        btc_ema20d=btc_ema,
        btc_regime_ok=btc_regime_ok,
        eligible_symbol_count=eligible_count,
        candidates=tuple(candidates),
    )
