"""Deterministic pure-stdlib 4-alpha signal and target-weight engine.

All calculations operate strictly on CLOSED UTC daily bars (<= yesterday 23:59:59 UTC).
Zero third-party dependencies (pure Python stdlib) so CI and production hosts run identically.
"""

from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Collection, Dict, List, Mapping, Optional, Sequence, Tuple

from .spec import (
    DualSleeveBreakoutOverlayParams,
    MICRO_10C_EXCLUDED_SYMBOLS,
    MICRO_10C_HYSTERESIS,
    MICRO_10C_TARGET_GROSS,
    MICRO_10C_TOP_K,
    RiskLimits,
    StrategyProfile,
    dual_sleeve_breakout_params,
    full_market_oi_mom_params,
    is_dual_sleeve_breakout_profile,
    is_full_market_oi_mom_profile,
    is_micro_10c_profile,
    is_pure_crypto_symbol,
    micro_10c_target_gross,
    risk_limits_for_profile,
)


@dataclass(frozen=True)
class DailySeries:
    """Aligned closed UTC daily arrays for a single canonical symbol."""

    symbol: str
    day_ts_ms: Tuple[int, ...]
    high: Tuple[float, ...]
    close: Tuple[float, ...]
    oi_contracts: Tuple[float, ...]
    fr_bybit_daily: Tuple[float, ...]
    fr_binance_daily: Tuple[float, ...]
    turnover_usd: Tuple[float, ...] = ()
    premium_daily: Tuple[float, ...] = ()


@dataclass(frozen=True)
class SignalComputationResult:
    """Immutable output of one strictly causal daily signal computation."""

    signal_day_utc: str
    signal_day_ts_ms: int
    valid_symbol_count: int
    raw_weights_a: Dict[str, float]
    ema_weights_a: Dict[str, float]
    raw_weights_tsmom: Dict[str, float]
    ema_weights_tsmom: Dict[str, float]
    target_weights: Dict[str, float]
    alpha_scores: Dict[str, Dict[str, Optional[float]]]


def _is_pos_finite(v: float) -> bool:
    return math.isfinite(v) and v > 0.0


def _rolling_mean_tail(vals: Sequence[float], window: int, min_frac: float = 0.7) -> Optional[float]:
    if len(vals) < window:
        return None
    sl = [x for x in vals[-window:] if math.isfinite(x)]
    if len(sl) < max(1, int(window * min_frac)):
        return None
    return sum(sl) / len(sl)


def _rolling_std_tail(vals: Sequence[float], window: int, min_frac: float = 0.7) -> Optional[float]:
    if len(vals) < window:
        return None
    sl = [x for x in vals[-window:] if math.isfinite(x)]
    if len(sl) < max(2, int(window * min_frac)):
        return None
    mu = sum(sl) / len(sl)
    var = sum((x - mu) * (x - mu) for x in sl) / len(sl)
    return math.sqrt(max(var, 0.0))


def _cum_return(close: Sequence[float], k: int) -> Optional[float]:
    if len(close) <= k:
        return None
    c_now = close[-1]
    c_prev = close[-1 - k]
    if not (_is_pos_finite(c_now) and _is_pos_finite(c_prev)):
        return None
    return c_now / c_prev - 1.0


def _average_ranks(values: Sequence[float]) -> List[float]:
    """Compute tie-aware average ranks (matches pandas.Series.rank())."""
    n = len(values)
    order = sorted(range(n), key=lambda i: values[i])
    ranks = [0.0] * n
    i = 0
    while i < n:
        j = i
        while j + 1 < n and values[order[j + 1]] == values[order[i]]:
            j += 1
        avg_r = 0.5 * (i + j) + 1.0
        for k in range(i, j + 1):
            ranks[order[k]] = avg_r
        i = j + 1
    return ranks


def _cs_zscore(mapping: Mapping[str, Optional[float]], clip: float = 3.0) -> Dict[str, Optional[float]]:
    valid = [(k, v) for k, v in mapping.items() if v is not None and math.isfinite(v)]
    out: Dict[str, Optional[float]] = {k: None for k in mapping}
    if len(valid) < 2:
        return out
    mu = sum(v for _, v in valid) / len(valid)
    var = sum((v - mu) * (v - mu) for _, v in valid) / len(valid)
    sd = math.sqrt(max(var, 0.0)) + 1e-9
    for k, v in valid:
        z = (v - mu) / sd
        out[k] = max(-clip, min(clip, z))
    return out


def _median(vals: Sequence[float]) -> float:
    s = sorted(vals)
    n = len(s)
    mid = n // 2
    if n % 2 == 1:
        return s[mid]
    return 0.5 * (s[mid - 1] + s[mid])


def _cs_mad_zscore(
    mapping: Mapping[str, Optional[float]],
    clip: float = 4.0,
) -> Dict[str, Optional[float]]:
    """Robust MAD-scaled cross-sectional Z-score matching Engine 3C XS16."""
    valid = [(k, v) for k, v in mapping.items() if v is not None and math.isfinite(v)]
    out: Dict[str, Optional[float]] = {k: None for k in mapping}
    if len(valid) < 3:
        return out
    vals = [v for _, v in valid]
    med = _median(vals)
    mad = _median([abs(v - med) for v in vals]) * 1.4826
    if mad < 1e-12:
        mu = sum(vals) / len(vals)
        var = sum((v - mu) * (v - mu) for v in vals) / len(vals)
        scale = math.sqrt(max(var, 0.0))
    else:
        scale = mad
    if scale < 1e-12:
        for k, _ in valid:
            out[k] = 0.0
        return out
    for k, v in valid:
        z = (v - med) / scale
        out[k] = max(-clip, min(clip, z))
    return out


def _cs_rank_zscore(mapping: Mapping[str, Optional[float]], min_valid: int = 10) -> Dict[str, Optional[float]]:
    valid = [(k, v) for k, v in mapping.items() if v is not None and math.isfinite(v)]
    out: Dict[str, Optional[float]] = {k: None for k in mapping}
    if len(valid) < min_valid:
        return out
    keys = [k for k, _ in valid]
    vals = [v for _, v in valid]
    ranks = _average_ranks(vals)
    mu = sum(ranks) / len(ranks)
    var = sum((r - mu) * (r - mu) for r in ranks) / len(ranks)
    sd = math.sqrt(max(var, 0.0)) + 1e-9
    for k, r in zip(keys, ranks):
        out[k] = (r - mu) / sd
    return out


def _allocate_bounded_leg(
    raw_positive: Mapping[str, float],
    target_sum: float,
    single_coin_cap: float,
    min_weight_by_symbol: Optional[Mapping[str, float]] = None,
) -> Dict[str, float]:
    """Allocate target_sum across symbols proportional to raw_positive within [min_weight, single_coin_cap]."""
    syms = list(raw_positive.keys())
    if not syms or target_sum <= 1e-12 or single_coin_cap <= 1e-12:
        return {s: 0.0 for s in syms}

    floors = {
        s: min(
            single_coin_cap,
            max(0.0, float(min_weight_by_symbol.get(s, 0.0)) if min_weight_by_symbol is not None else 0.0),
        )
        for s in syms
    }
    sum_floor = sum(floors.values())
    sum_cap = len(syms) * single_coin_cap
    if target_sum >= sum_cap - 1e-12:
        return {s: single_coin_cap for s in syms}
    if sum_floor >= target_sum - 1e-12:
        if sum_floor <= target_sum + 1e-9:
            return dict(floors)
        scale = target_sum / max(sum_floor, 1e-12)
        return {s: min(single_coin_cap, f * scale) for s, f in floors.items()}

    bases = {s: max(float(raw_positive[s]), 1e-12) for s in syms}
    lo = 0.0
    hi = max(single_coin_cap / b for b in bases.values())
    for _ in range(60):
        mid = 0.5 * (lo + hi)
        cur = sum(min(single_coin_cap, max(floors[s], mid * bases[s])) for s in syms)
        if cur < target_sum:
            lo = mid
        else:
            hi = mid
    alpha = 0.5 * (lo + hi)
    return {s: min(single_coin_cap, max(floors[s], alpha * bases[s])) for s in syms}


def _rebalance_dollar_neutral_legs(
    weights: Mapping[str, float],
    single_coin_cap: float,
    target_leg_cap: float = 0.5,
    min_weight_by_symbol: Optional[Mapping[str, float]] = None,
) -> Dict[str, float]:
    """Re-equalize long and short leg totals while enforcing [min_weight, single_coin_cap]."""
    loc = {s: float(w) for s, w in weights.items()}
    long_raw = {s: w for s, w in loc.items() if w > 0.0}
    short_raw = {s: -w for s, w in loc.items() if w < 0.0}
    l_sum = sum(long_raw.values())
    s_sum = sum(short_raw.values())
    floors_ok = True
    if min_weight_by_symbol is not None:
        for s, w in long_raw.items():
            if w + 1e-9 < min(single_coin_cap, float(min_weight_by_symbol.get(s, 0.0))):
                floors_ok = False
                break
        if floors_ok:
            for s, w in short_raw.items():
                if w + 1e-9 < min(single_coin_cap, float(min_weight_by_symbol.get(s, 0.0))):
                    floors_ok = False
                    break
    if (
        floors_ok
        and abs(l_sum - s_sum) <= 1e-9
        and l_sum <= target_leg_cap + 1e-9
        and s_sum <= target_leg_cap + 1e-9
    ):
        return loc
    if not long_raw or not short_raw or l_sum <= 1e-12 or s_sum <= 1e-12:
        return {s: 0.0 for s in loc}

    target_leg = min(target_leg_cap, len(long_raw) * single_coin_cap, len(short_raw) * single_coin_cap)
    if target_leg <= 1e-9:
        return {s: 0.0 for s in loc}

    if min_weight_by_symbol is not None:
        l_alloc = _allocate_bounded_leg(long_raw, target_leg, single_coin_cap, min_weight_by_symbol)
        s_alloc = _allocate_bounded_leg(short_raw, target_leg, single_coin_cap, min_weight_by_symbol)
        common_leg = min(sum(l_alloc.values()), sum(s_alloc.values()))
        if common_leg <= 1e-9:
            return {s: 0.0 for s in loc}
        if sum(l_alloc.values()) > common_leg + 1e-12:
            l_alloc = _allocate_bounded_leg(l_alloc, common_leg, single_coin_cap, min_weight_by_symbol)
        if sum(s_alloc.values()) > common_leg + 1e-12:
            s_alloc = _allocate_bounded_leg(s_alloc, common_leg, single_coin_cap, min_weight_by_symbol)
        out = {s: 0.0 for s in loc}
        for s, w in l_alloc.items():
            out[s] = w
        for s, w in s_alloc.items():
            out[s] = -w
        return out

    n_l = len(long_raw)
    n_s = len(short_raw)
    target_leg = min(target_leg_cap, n_l * single_coin_cap, n_s * single_coin_cap)
    if target_leg <= 1e-9 or l_sum <= 1e-12 or s_sum <= 1e-12:
        return {s: 0.0 for s in loc}

    for _ in range(12):
        l_cur = sum(w for w in loc.values() if w > 0.0)
        s_cur = sum(-w for w in loc.values() if w < 0.0)
        if l_cur > 0.0:
            sc_l = target_leg / l_cur
            for s in list(loc):
                if loc[s] > 0.0:
                    loc[s] = min(single_coin_cap, loc[s] * sc_l)
        if s_cur > 0.0:
            sc_s = target_leg / s_cur
            for s in list(loc):
                if loc[s] < 0.0:
                    loc[s] = max(-single_coin_cap, loc[s] * sc_s)
        if abs(sum(w for w in loc.values() if w > 0.0) - target_leg) < 1e-9 and abs(
            sum(-w for w in loc.values() if w < 0.0) - target_leg
        ) < 1e-9:
            break

    l_final = sum(w for w in loc.values() if w > 0.0)
    s_final = sum(-w for w in loc.values() if w < 0.0)
    common_leg = min(l_final, s_final)
    if common_leg <= 1e-9:
        return {s: 0.0 for s in loc}
    if l_final > common_leg + 1e-12:
        ratio = common_leg / l_final
        for s in list(loc):
            if loc[s] > 0.0:
                loc[s] *= ratio
    if s_final > common_leg + 1e-12:
        ratio = common_leg / s_final
        for s in list(loc):
            if loc[s] < 0.0:
                loc[s] *= ratio
    return loc


def _compute_cs_dollar_neutral_weights(
    score_map: Mapping[str, Optional[float]],
    vol14_map: Mapping[str, Optional[float]],
    symbols: Sequence[str],
    single_coin_cap: float = 0.10,
    vol_clip: Tuple[float, float] = (0.01, 0.25),
) -> Dict[str, float]:
    """Convert cross-sectional scores into strictly 0.5x Long / 0.5x Short capped weights."""
    valid_syms = [
        s
        for s in symbols
        if score_map.get(s) is not None
        and math.isfinite(score_map[s])  # type: ignore[arg-type]
        and vol14_map.get(s) is not None
        and math.isfinite(vol14_map[s])  # type: ignore[arg-type]
        and vol14_map[s] > 1e-5  # type: ignore[operator]
    ]
    weights = {s: 0.0 for s in symbols}
    if len(valid_syms) < 10:
        return weights

    vals = [float(score_map[s]) for s in valid_syms]  # type: ignore[arg-type]
    ranks = _average_ranks(vals)
    mu = sum(ranks) / len(ranks)
    sd = math.sqrt(sum((r - mu) * (r - mu) for r in ranks) / len(ranks)) + 1e-9

    raw: Dict[str, float] = {}
    for s, r in zip(valid_syms, ranks):
        sc = (r - mu) / sd
        v_clipped = max(vol_clip[0], min(vol_clip[1], float(vol14_map[s])))  # type: ignore[arg-type]
        raw[s] = sc / v_clipped

    longs = {s: w for s, w in raw.items() if w > 0.0}
    shorts = {s: w for s, w in raw.items() if w < 0.0}
    if not longs or not shorts:
        return weights

    sum_l = sum(longs.values())
    sum_s = sum(-w for w in shorts.values())
    target_leg = min(0.5, len(longs) * single_coin_cap, len(shorts) * single_coin_cap)
    if target_leg <= 1e-9:
        return weights

    loc: Dict[str, float] = {}
    for s in valid_syms:
        if s in longs:
            loc[s] = min(single_coin_cap, target_leg * longs[s] / sum_l)
        elif s in shorts:
            loc[s] = max(-single_coin_cap, -target_leg * (-shorts[s]) / sum_s)
        else:
            loc[s] = 0.0

    # Iterative cap-preserving renormalization so both legs converge to exact target_leg (net = 0).
    for _ in range(12):
        l_sum = sum(w for w in loc.values() if w > 0.0)
        s_sum = sum(-w for w in loc.values() if w < 0.0)
        if l_sum > 0.0:
            scale_l = target_leg / l_sum
            for s in list(loc):
                if loc[s] > 0.0:
                    loc[s] = min(single_coin_cap, loc[s] * scale_l)
        if s_sum > 0.0:
            scale_s = target_leg / s_sum
            for s in list(loc):
                if loc[s] < 0.0:
                    loc[s] = max(-single_coin_cap, loc[s] * scale_s)
        if abs(sum(w for w in loc.values() if w > 0.0) - target_leg) < 1e-9 and abs(
            sum(-w for w in loc.values() if w < 0.0) - target_leg
        ) < 1e-9:
            break

    # Final exact dollar-neutral equalization: never return a net-biased leg if one side hit cap.
    l_final = sum(w for w in loc.values() if w > 0.0)
    s_final = sum(-w for w in loc.values() if w < 0.0)
    common_leg = min(l_final, s_final)
    if common_leg <= 1e-9:
        return weights
    if l_final > common_leg + 1e-12:
        ratio = common_leg / l_final
        for s in list(loc):
            if loc[s] > 0.0:
                loc[s] *= ratio
    if s_final > common_leg + 1e-12:
        ratio = common_leg / s_final
        for s in list(loc):
            if loc[s] < 0.0:
                loc[s] *= ratio

    for s, w in loc.items():
        weights[s] = w
    return weights


def _compute_tsmom_weights(
    tsmom_map: Mapping[str, Optional[float]],
    vol14_map: Mapping[str, Optional[float]],
    symbols: Sequence[str],
    single_coin_cap: float = 0.15,
    vol_clip: Tuple[float, float] = (0.015, 0.25),
) -> Dict[str, float]:
    """Convert time-series momentum signals in [-1, 1] into vol-targeted 1.0x gross capped weights."""
    valid_syms = [
        s
        for s in symbols
        if tsmom_map.get(s) is not None
        and math.isfinite(tsmom_map[s])  # type: ignore[arg-type]
        and vol14_map.get(s) is not None
        and math.isfinite(vol14_map[s])  # type: ignore[arg-type]
        and vol14_map[s] > 1e-5  # type: ignore[operator]
    ]
    weights = {s: 0.0 for s in symbols}
    if len(valid_syms) < 5:
        return weights

    raw: Dict[str, float] = {}
    for s in valid_syms:
        sig = max(-1.0, min(1.0, float(tsmom_map[s])))  # type: ignore[arg-type]
        v_c = max(vol_clip[0], min(vol_clip[1], float(vol14_map[s])))  # type: ignore[arg-type]
        raw[s] = sig / v_c
    tot = sum(abs(w) for w in raw.values())
    if tot <= 0.0:
        return weights

    loc = {s: max(-single_coin_cap, min(single_coin_cap, w / tot)) for s, w in raw.items()}
    tot2 = sum(abs(w) for w in loc.values())
    if tot2 > 1.0:
        loc = {s: w / tot2 for s, w in loc.items()}
    for s, w in loc.items():
        weights[s] = w
    return weights


def _select_micro_10c_weights(
    base_weights: Mapping[str, float],
    prev_live_weights: Optional[Mapping[str, float]],
    symbols: Sequence[str],
    limits: RiskLimits,
    tradable_symbols: Optional[Collection[str]] = None,
    target_gross_cap: float = MICRO_10C_TARGET_GROSS,
    banned_symbols: Optional[Collection[str]] = None,
) -> Dict[str, float]:
    """Select concentrated equal-weight dollar-neutral Top-5L+5S portfolio with rank hysteresis.

    Excludes high-minOrderQty majors (BTC/ETH/BNB/LTC) and any symbol failing live lotSize /
    minNotional verification at current NAV (`tradable_symbols`), and fails closed unless a
    complete 5-Long + 5-Short balanced portfolio can be formed.
    """
    excluded = frozenset(MICRO_10C_EXCLUDED_SYMBOLS) | (
        frozenset(banned_symbols) if banned_symbols is not None else frozenset()
    )
    allowed = frozenset(tradable_symbols) if tradable_symbols is not None else None
    elig = [
        (s, float(base_weights.get(s, 0.0)))
        for s in symbols
        if s not in excluded
        and (allowed is None or s in allowed)
        and abs(float(base_weights.get(s, 0.0))) > 1e-9
    ]
    pos_list = sorted((x for x in elig if x[1] > 0.0), key=lambda x: (-x[1], x[0]))
    neg_list = sorted((x for x in elig if x[1] < 0.0), key=lambda x: (x[1], x[0]))

    top_k = MICRO_10C_TOP_K
    hyst = MICRO_10C_HYSTERESIS
    if prev_live_weights is not None:
        held_long = {
            s for s, w in prev_live_weights.items() if w > 1e-9 and s not in excluded and (allowed is None or s in allowed)
        }
        held_short = {
            s for s, w in prev_live_weights.items() if w < -1e-9 and s not in excluded and (allowed is None or s in allowed)
        }
        l_band = {s for s, _ in pos_list[: top_k + hyst]}
        s_band = {s for s, _ in neg_list[: top_k + hyst]}
        chosen_l = [s for s, _ in pos_list if s in held_long and s in l_band][:top_k]
        for s, _ in pos_list:
            if len(chosen_l) >= top_k:
                break
            if s not in chosen_l:
                chosen_l.append(s)
        chosen_s = [s for s, _ in neg_list if s in held_short and s in s_band][:top_k]
        for s, _ in neg_list:
            if len(chosen_s) >= top_k:
                break
            if s not in chosen_s:
                chosen_s.append(s)
    else:
        chosen_l = [s for s, _ in pos_list[:top_k]]
        chosen_s = [s for s, _ in neg_list[:top_k]]

    if len(chosen_l) < top_k or len(chosen_s) < top_k:
        raise ValueError(
            f"fail-closed: main_b_micro_10c requires {top_k} tradeable longs and {top_k} tradeable shorts "
            f"(got {len(chosen_l)}L / {len(chosen_s)}S at current equity and exchange lot rules)"
        )

    target_gross = min(limits.max_gross_leverage, target_gross_cap)
    leg_w = min(limits.max_single_coin_weight, (target_gross * 0.5) / top_k)
    out = {s: 0.0 for s in symbols}
    for s in chosen_l[:top_k]:
        out[s] = leg_w
    for s in chosen_s[:top_k]:
        out[s] = -leg_w
    return out


def _compute_full_market_oi_mom_result(
    series_by_symbol: Mapping[str, DailySeries],
    profile: StrategyProfile,
    signal_day_utc: str,
    signal_day_ts_ms: int,
    prev_live_weights: Optional[Mapping[str, float]],
    apply_deadband: bool,
    eff_limits: RiskLimits,
    tradable_symbols: Optional[Collection[str]],
    min_weight_by_symbol: Optional[Mapping[str, float]] = None,
    banned_symbols: Optional[Collection[str]] = None,
) -> SignalComputationResult:
    """Engine 3C XS16: Full-market dynamic XS OI + 30d Momentum + Premium + Funding L/S.

    Score = z_mad(r30) + 0.5*z_mad(coin_oi_7d) + 0.5*z_mad(coin_oi_1d) + z_mad(prem_1d) + z_mad(fr_3d).
    Shorts strictly enforce 24h Bybit funding >= short_fr24_floor_bps (-10bp/24h default)
    and 7d coin-OI growth <= short_oi_7d_cap (+25% default) to prevent short-squeeze bleed.
    """
    fm = full_market_oi_mom_params(profile)
    if fm.long_oi_7d_floor is not None and fm.long_oi_7d_floor <= -1.0:
        raise ValueError(f"invalid long_oi_7d_floor <= -1.0: {fm.long_oi_7d_floor}")
    if fm.short_oi_7d_cap is not None and fm.short_oi_7d_cap <= -1.0:
        raise ValueError(f"invalid short_oi_7d_cap <= -1.0: {fm.short_oi_7d_cap}")
    symbols = list(series_by_symbol.keys())
    allowed = frozenset(tradable_symbols) if tradable_symbols is not None else None
    fr_short_floor = fm.short_fr24_floor_bps / 1e4

    vol14_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    r30_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    r7_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    coi7_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    coi1_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    prem1_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    fr3_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    fr1_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    eligible_flags: Dict[str, bool] = {s: False for s in symbols}

    for sym in symbols:
        if not is_pure_crypto_symbol(sym):
            continue
        if allowed is not None and sym not in allowed:
            continue
        ds = series_by_symbol[sym]
        n = len(ds.close)
        if n < 31:
            continue
        if len(ds.turnover_usd) != n or len(ds.premium_daily) != n:
            continue
        c_now = ds.close[-1]
        oi_now = ds.oi_contracts[-1]
        turn_now = ds.turnover_usd[-1]
        prem_now = ds.premium_daily[-1]
        fr_now = ds.fr_bybit_daily[-1]
        if not (
            _is_pos_finite(c_now)
            and _is_pos_finite(oi_now)
            and _is_pos_finite(turn_now)
            and math.isfinite(prem_now)
            and math.isfinite(fr_now)
        ):
            continue
        if turn_now < fm.min_turn_24h_usd:
            continue
        if (oi_now * c_now) < fm.min_oi_usd:
            continue

        ret1: List[float] = [float("nan")] * n
        for i in range(1, n):
            if _is_pos_finite(ds.close[i]) and _is_pos_finite(ds.close[i - 1]):
                ret1[i] = ds.close[i] / ds.close[i - 1] - 1.0
        vol14 = _rolling_std_tail(ret1, 14)
        r30 = _cum_return(ds.close, 30)
        r7 = _cum_return(ds.close, 7)
        fr3 = _rolling_mean_tail(ds.fr_bybit_daily, 3, min_frac=0.66)
        oi_prev7 = ds.oi_contracts[-8]
        oi_prev1 = ds.oi_contracts[-2]
        coi7 = math.log(oi_now / oi_prev7) if _is_pos_finite(oi_prev7) else None
        coi1 = math.log(oi_now / oi_prev1) if _is_pos_finite(oi_prev1) else None
        if (
            vol14 is None
            or vol14 <= 1e-5
            or r30 is None
            or coi7 is None
            or coi1 is None
            or fr3 is None
        ):
            continue
        vol14_map[sym] = vol14
        r30_map[sym] = r30
        r7_map[sym] = r7
        coi7_map[sym] = coi7
        coi1_map[sym] = coi1
        prem1_map[sym] = prem_now
        fr3_map[sym] = fr3
        fr1_map[sym] = fr_now
        eligible_flags[sym] = True

    valid_syms = [s for s in symbols if eligible_flags[s]]
    valid_symbol_count = len(valid_syms)
    if valid_symbol_count < eff_limits.min_valid_universe_symbols:
        raise ValueError(
            f"fail-closed: valid full-market universe {valid_symbol_count} < min {eff_limits.min_valid_universe_symbols}"
        )

    z_r30 = _cs_mad_zscore({s: r30_map[s] for s in valid_syms}, clip=4.0)
    z_coi7 = _cs_mad_zscore({s: coi7_map[s] for s in valid_syms}, clip=4.0)
    z_coi1 = _cs_mad_zscore({s: coi1_map[s] for s in valid_syms}, clip=4.0)
    z_prem1 = _cs_mad_zscore({s: prem1_map[s] for s in valid_syms}, clip=4.0)
    z_fr3 = _cs_mad_zscore({s: fr3_map[s] for s in valid_syms}, clip=4.0)
    z_vol14: Dict[str, Optional[float]] = (
        _cs_mad_zscore({s: vol14_map[s] for s in valid_syms}, clip=4.0)
        if fm.vol_zscore_penalty != 0.0
        else {s: 0.0 for s in valid_syms}
    )

    score_map: Dict[str, Optional[float]] = {s: None for s in symbols}
    scored: List[Tuple[str, float]] = []
    for s in valid_syms:
        vals = (z_r30[s], z_coi7[s], z_coi1[s], z_prem1[s], z_fr3[s], z_vol14[s])
        if any(v is None for v in vals):
            continue
        sc = (
            float(z_r30[s])  # type: ignore[arg-type]
            + 0.5 * float(z_coi7[s])  # type: ignore[arg-type]
            + 0.5 * float(z_coi1[s])  # type: ignore[arg-type]
            + float(z_prem1[s])  # type: ignore[arg-type]
            + float(z_fr3[s])  # type: ignore[arg-type]
            - fm.vol_zscore_penalty * float(z_vol14[s])  # type: ignore[arg-type]
        )
        score_map[s] = sc
        scored.append((s, sc))

    scored_desc = sorted(scored, key=lambda x: (-x[1], x[0]))
    scored_asc = sorted(scored, key=lambda x: (x[1], x[0]))
    top_k = fm.top_k_per_side
    min_required_per_side = min(top_k, max(5, top_k // 2))

    banned_set = frozenset(banned_symbols) if banned_symbols is not None else frozenset()
    long_oi_7d_log_floor = (
        math.log1p(fm.long_oi_7d_floor) if fm.long_oi_7d_floor is not None else None
    )
    long_prem_cap = (fm.long_prem_cap_bps / 1e4) if fm.long_prem_cap_bps is not None else None
    long_fr_cap = (fm.long_fr24_cap_bps / 1e4) if fm.long_fr24_cap_bps is not None else None
    long_cands = [
        s
        for s, _ in scored_desc
        if s not in banned_set
        and (
            fm.long_r7_floor is None
            or (r7_map[s] is not None and float(r7_map[s]) >= fm.long_r7_floor)  # type: ignore[arg-type]
        )
        and (
            long_oi_7d_log_floor is None
            or (coi7_map[s] is not None and float(coi7_map[s]) >= long_oi_7d_log_floor)  # type: ignore[arg-type]
        )
        and (
            long_prem_cap is None
            or (prem1_map[s] is not None and float(prem1_map[s]) <= long_prem_cap)  # type: ignore[arg-type]
        )
        and (
            long_fr_cap is None
            or (fr1_map[s] is not None and float(fr1_map[s]) <= long_fr_cap)  # type: ignore[arg-type]
        )
    ]
    chosen_l = long_cands[:top_k]
    chosen_l_set = set(chosen_l)
    short_oi_7d_log_cap = (
        math.log1p(fm.short_oi_7d_cap) if fm.short_oi_7d_cap is not None else None
    )
    short_cands = [
        s
        for s, _ in scored_asc
        if s not in chosen_l_set
        and s not in banned_set
        and fr1_map[s] is not None
        and float(fr1_map[s]) >= fr_short_floor  # type: ignore[arg-type]
        and (
            short_oi_7d_log_cap is None
            or (
                coi7_map[s] is not None
                and float(coi7_map[s]) <= short_oi_7d_log_cap  # type: ignore[arg-type]
            )
        )
    ]
    chosen_s = short_cands[:top_k]

    n_side = min(len(chosen_l), len(chosen_s), top_k)
    if n_side < min_required_per_side:
        oi_msg = (
            f", coin_oi_7d <= +{fm.short_oi_7d_cap * 100.0:.0f}%"
            if fm.short_oi_7d_cap is not None
            else ""
        )
        raise ValueError(
            f"fail-closed: {profile.value} requires >= {min_required_per_side} balanced longs and squeeze-guarded shorts "
            f"(got {len(chosen_l)}L / {len(chosen_s)}S with short_fr24 >= {fm.short_fr24_floor_bps:.1f}bp{oi_msg})"
        )
    chosen_l = chosen_l[:n_side]
    chosen_s = chosen_s[:n_side]

    target_gross = min(eff_limits.max_gross_leverage, fm.target_gross_leverage)
    cap = min(eff_limits.cs_single_coin_cap, eff_limits.max_single_coin_weight)
    target_leg = min(target_gross * 0.5, len(chosen_l) * cap, len(chosen_s) * cap)
    if target_leg <= 1e-9:
        raise ValueError("fail-closed: non-positive target leg exposure")

    def _inv_vol_leg(leg_syms: Sequence[str], sign: float) -> Dict[str, float]:
        inv_v = {
            s: 1.0 / max(0.015, min(0.25, float(vol14_map[s])))  # type: ignore[arg-type]
            for s in leg_syms
        }
        w_leg = _allocate_bounded_leg(
            raw_positive=inv_v,
            target_sum=target_leg,
            single_coin_cap=cap,
            min_weight_by_symbol=min_weight_by_symbol,
        )
        return {s: sign * w for s, w in w_leg.items()}

    w_long = _inv_vol_leg(chosen_l, 1.0)
    w_short = _inv_vol_leg(chosen_s, -1.0)
    l_sum = sum(w_long.values())
    s_sum = sum(-w for w in w_short.values())
    common_leg = min(l_sum, s_sum)
    if l_sum > common_leg + 1e-12:
        l_pos = _allocate_bounded_leg(w_long, common_leg, cap, min_weight_by_symbol)
        w_long = dict(l_pos)
    if s_sum > common_leg + 1e-12:
        s_pos = _allocate_bounded_leg(
            {s: -w for s, w in w_short.items()}, common_leg, cap, min_weight_by_symbol
        )
        w_short = {s: -w for s, w in s_pos.items()}

    raw_w_a = {s: 0.0 for s in symbols}
    for s, w in w_long.items():
        raw_w_a[s] = w
    for s, w in w_short.items():
        raw_w_a[s] = w
    raw_w_t = {s: 0.0 for s in symbols}

    target = dict(raw_w_a)
    if apply_deadband and prev_live_weights is not None and eff_limits.deadband_min_delta_w > 0.0:
        for s in symbols:
            cur_w = float(prev_live_weights.get(s, 0.0))
            if (
                target[s] != 0.0
                and (cur_w * target[s] > 0.0)
                and abs(target[s] - cur_w) < eff_limits.deadband_min_delta_w
            ):
                target[s] = cur_w
        # Re-enforce exact dollar-neutral long/short leg balance preserving profile cap & target_leg after deadband.
        target = _rebalance_dollar_neutral_legs(
            target,
            single_coin_cap=cap,
            target_leg_cap=target_leg,
            min_weight_by_symbol=min_weight_by_symbol,
        )

    for s in symbols:
        target[s] = max(-cap, min(cap, target[s]))
    gross_cap = min(eff_limits.max_gross_leverage, target_gross)
    gross = sum(abs(w) for w in target.values())
    if gross > gross_cap and gross > 0.0:
        scale = gross_cap / gross
        target = {s: w * scale for s, w in target.items()}

    alpha_scores = {
        s: {
            "r30": r30_map[s],
            "r7": r7_map[s],
            "coin_oi_7d": coi7_map[s],
            "coin_oi_1d": coi1_map[s],
            "prem_1d": prem1_map[s],
            "fr_3d": fr3_map[s],
            "fr_1d": fr1_map[s],
            "score_xs16": score_map[s],
            "vol14": vol14_map[s],
        }
        for s in symbols
    }
    return SignalComputationResult(
        signal_day_utc=signal_day_utc,
        signal_day_ts_ms=signal_day_ts_ms,
        valid_symbol_count=valid_symbol_count,
        raw_weights_a=raw_w_a,
        ema_weights_a=dict(raw_w_a),
        raw_weights_tsmom=raw_w_t,
        ema_weights_tsmom=dict(raw_w_t),
        target_weights=target,
        alpha_scores=alpha_scores,
    )


def compute_target_weights(
    series_by_symbol: Mapping[str, DailySeries],
    profile: StrategyProfile,
    prev_ema_weights_a: Optional[Mapping[str, float]] = None,
    prev_ema_weights_tsmom: Optional[Mapping[str, float]] = None,
    prev_live_weights: Optional[Mapping[str, float]] = None,
    apply_deadband: bool = True,
    limits: Optional[RiskLimits] = None,
    tradable_symbols: Optional[Collection[str]] = None,
    min_weight_by_symbol: Optional[Mapping[str, float]] = None,
    banned_symbols: Optional[Collection[str]] = None,
) -> SignalComputationResult:
    """Compute strictly causal target portfolio weights from closed daily series.

    Raises ValueError fail-closed if history is empty, timestamps misalign, or valid symbols < min.
    """
    eff_limits = limits if limits is not None else risk_limits_for_profile(profile)
    if not series_by_symbol:
        raise ValueError("empty series_by_symbol")

    symbols = list(series_by_symbol.keys())
    last_ts_set = {s.day_ts_ms[-1] for s in series_by_symbol.values() if s.day_ts_ms}
    if len(last_ts_set) != 1:
        raise ValueError(f"misaligned closing day timestamps across symbols: {sorted(last_ts_set)}")
    signal_day_ts_ms = next(iter(last_ts_set))

    import datetime

    signal_day_utc = datetime.datetime.fromtimestamp(
        signal_day_ts_ms / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%d")

    if is_full_market_oi_mom_profile(profile):
        return _compute_full_market_oi_mom_result(
            series_by_symbol=series_by_symbol,
            profile=profile,
            signal_day_utc=signal_day_utc,
            signal_day_ts_ms=signal_day_ts_ms,
            prev_live_weights=prev_live_weights,
            apply_deadband=apply_deadband,
            eff_limits=eff_limits,
            tradable_symbols=tradable_symbols,
            min_weight_by_symbol=min_weight_by_symbol,
            banned_symbols=banned_symbols,
        )

    vol14_map: Dict[str, Optional[float]] = {}
    carry7_map: Dict[str, Optional[float]] = {}
    sharpe7_map: Dict[str, Optional[float]] = {}
    oi_u7_map: Dict[str, Optional[float]] = {}
    hi30_map: Dict[str, Optional[float]] = {}
    tsmom_map: Dict[str, Optional[float]] = {}

    for sym in symbols:
        ds = series_by_symbol[sym]
        n = len(ds.close)
        if n < 31:
            vol14_map[sym] = None
            carry7_map[sym] = None
            sharpe7_map[sym] = None
            oi_u7_map[sym] = None
            hi30_map[sym] = None
            tsmom_map[sym] = None
            continue

        # Daily close-to-close simple returns
        ret1: List[float] = [float("nan")] * n
        for i in range(1, n):
            if _is_pos_finite(ds.close[i]) and _is_pos_finite(ds.close[i - 1]):
                ret1[i] = ds.close[i] / ds.close[i - 1] - 1.0
        vol14 = _rolling_std_tail(ret1, 14)
        vol14_map[sym] = vol14

        # Alpha 1: Dual-Exch Carry7d = -mean(0.5*(fr_bb + fr_bn), 7d)
        dual_fr = [
            0.5 * (bb + bn) if (math.isfinite(bb) and math.isfinite(bn)) else float("nan")
            for bb, bn in zip(ds.fr_bybit_daily, ds.fr_binance_daily)
        ]
        fr7 = _rolling_mean_tail(dual_fr, 7)
        carry7_map[sym] = (-fr7) if fr7 is not None else None

        # Alpha 2 components: r7 / vol14 and log(oi_usd_t / oi_usd_{t-7})
        r7 = _cum_return(ds.close, 7)
        sharpe7_map[sym] = (
            (r7 / max(vol14, 1e-4)) if (r7 is not None and vol14 is not None) else None
        )
        if n > 7 and _is_pos_finite(ds.oi_contracts[-1]) and _is_pos_finite(ds.oi_contracts[-8]) and _is_pos_finite(ds.close[-1]) and _is_pos_finite(ds.close[-8]):
            oi_now = ds.oi_contracts[-1] * ds.close[-1]
            oi_prev = ds.oi_contracts[-8] * ds.close[-8]
            oi_u7_map[sym] = math.log(oi_now / oi_prev)
        else:
            oi_u7_map[sym] = None

        # Alpha 3: HighProx_30d = close_t / max(high_{t-29..t})
        h30_vals = [x for x in ds.high[-30:] if _is_pos_finite(x)]
        if len(h30_vals) >= 21 and _is_pos_finite(ds.close[-1]):
            hi30_map[sym] = ds.close[-1] / max(h30_vals)
        else:
            hi30_map[sym] = None

        # Alpha 4: TSMOM_14_30_60d
        r14 = _cum_return(ds.close, 14)
        r30 = _cum_return(ds.close, 30)
        r60 = _cum_return(ds.close, 60)
        if r14 is not None and r30 is not None and r60 is not None and vol14 is not None:
            v_floor = max(vol14, 1e-4)
            tsmom_map[sym] = (
                math.tanh(r14 / (v_floor * math.sqrt(14.0)))
                + math.tanh(r30 / (v_floor * math.sqrt(30.0)))
                + math.tanh(r60 / (v_floor * math.sqrt(60.0)))
            ) / 3.0
        else:
            tsmom_map[sym] = None

    # Cross-sectional SpotLed_RetMinusOIU7
    z_sh7 = _cs_zscore(sharpe7_map, clip=3.0)
    z_oi7 = _cs_zscore(oi_u7_map, clip=3.0)
    spot_led_map: Dict[str, Optional[float]] = {
        s: (z_sh7[s] - z_oi7[s]) if (z_sh7[s] is not None and z_oi7[s] is not None) else None
        for s in symbols
    }

    # Cross-sectional rank-zscore blend for SignalNet-3F
    rk_carry = _cs_rank_zscore(carry7_map)
    rk_spot = _cs_rank_zscore(spot_led_map)
    rk_hi30 = _cs_rank_zscore(hi30_map)

    if profile == StrategyProfile.SOLO_CARRY7D:
        cs_score_map = carry7_map
    else:
        cs_score_map = {
            s: (0.50 * rk_carry[s] + 0.30 * rk_spot[s] + 0.20 * rk_hi30[s])
            if (rk_carry[s] is not None and rk_spot[s] is not None and rk_hi30[s] is not None)
            else None
            for s in symbols
        }

    valid_symbol_count = sum(
        1
        for s in symbols
        if cs_score_map.get(s) is not None
        and vol14_map.get(s) is not None
        and (vol14_map[s] or 0.0) > 1e-5
    )
    if valid_symbol_count < eff_limits.min_valid_universe_symbols:
        raise ValueError(
            f"fail-closed: valid universe {valid_symbol_count} < min {eff_limits.min_valid_universe_symbols}"
        )

    raw_w_a = _compute_cs_dollar_neutral_weights(
        cs_score_map, vol14_map, symbols, single_coin_cap=eff_limits.cs_single_coin_cap
    )
    raw_w_t = _compute_tsmom_weights(
        tsmom_map, vol14_map, symbols, single_coin_cap=eff_limits.tsmom_single_coin_cap
    )

    ema = eff_limits.ema_smoothing
    ema_w_a: Dict[str, float] = {}
    ema_w_t: Dict[str, float] = {}
    for s in symbols:
        if prev_ema_weights_a is None:
            ema_w_a[s] = raw_w_a[s]
        else:
            ema_w_a[s] = ema * raw_w_a[s] + (1.0 - ema) * float(prev_ema_weights_a.get(s, 0.0))

        if prev_ema_weights_tsmom is None:
            ema_w_t[s] = raw_w_t[s]
        else:
            ema_w_t[s] = ema * raw_w_t[s] + (1.0 - ema) * float(prev_ema_weights_tsmom.get(s, 0.0))

    banned_canon_set = frozenset(banned_symbols) if banned_symbols is not None else frozenset()
    if banned_canon_set and not is_micro_10c_profile(profile):
        for s_b in banned_canon_set:
            if s_b in raw_w_a:
                raw_w_a[s_b] = 0.0
            if s_b in raw_w_t:
                raw_w_t[s_b] = 0.0
            if s_b in ema_w_a:
                ema_w_a[s_b] = 0.0
            if s_b in ema_w_t:
                ema_w_t[s_b] = 0.0

    # Re-equalize dollar-neutral legs if any previously held symbol exited the active universe!
    ema_w_a = _rebalance_dollar_neutral_legs(ema_w_a, single_coin_cap=eff_limits.cs_single_coin_cap)

    if profile == StrategyProfile.MAIN_B_ALLWEATHER_4F:
        target = {s: 0.85 * ema_w_a[s] + 0.15 * ema_w_t[s] for s in symbols}
    elif is_micro_10c_profile(profile):
        base_4f = {s: 0.85 * ema_w_a[s] + 0.15 * ema_w_t[s] for s in symbols}
        target = _select_micro_10c_weights(
            base_4f,
            prev_live_weights,
            symbols,
            eff_limits,
            tradable_symbols=tradable_symbols,
            target_gross_cap=micro_10c_target_gross(profile),
            banned_symbols=banned_canon_set or None,
        )
    else:
        target = dict(ema_w_a)

    # Apply deadband only when we have an existing live position vector (never on cold start).
    if apply_deadband and prev_live_weights is not None and eff_limits.deadband_min_delta_w > 0.0:
        for s in symbols:
            if s in banned_canon_set:
                continue
            cur_w = float(prev_live_weights.get(s, 0.0))
            if is_micro_10c_profile(profile):
                # Never suppress explicit exits (target==0) or sign flips on concentrated 10-coin rotation.
                if target[s] != 0.0 and (cur_w * target[s] > 0.0) and abs(target[s] - cur_w) < eff_limits.deadband_min_delta_w:
                    target[s] = cur_w
            elif abs(target[s] - cur_w) < eff_limits.deadband_min_delta_w:
                target[s] = cur_w

    # Enforce hard safety caps post-deadband.
    for s in symbols:
        target[s] = max(-eff_limits.max_single_coin_weight, min(eff_limits.max_single_coin_weight, target[s]))
    gross = sum(abs(w) for w in target.values())
    if gross > eff_limits.max_gross_leverage and gross > 0.0:
        scale = eff_limits.max_gross_leverage / gross
        target = {s: w * scale for s, w in target.items()}

    alpha_scores = {
        s: {
            "carry7": carry7_map[s],
            "spot_led": spot_led_map[s],
            "hi30": hi30_map[s],
            "tsmom": tsmom_map[s],
            "vol14": vol14_map[s],
        }
        for s in symbols
    }
    return SignalComputationResult(
        signal_day_utc=signal_day_utc,
        signal_day_ts_ms=signal_day_ts_ms,
        valid_symbol_count=valid_symbol_count,
        raw_weights_a=raw_w_a,
        ema_weights_a=ema_w_a,
        raw_weights_tsmom=raw_w_t,
        ema_weights_tsmom=ema_w_t,
        target_weights=target,
        alpha_scores=alpha_scores,
    )


@dataclass(frozen=True)
class Bar4hOverlaySeries:
    """Strictly closed UTC 4h candles + coin-OI + perp premium for Sleeve B breakout scans."""

    symbol: str
    bar_ts_ms: Tuple[int, ...]
    high: Tuple[float, ...]
    low: Tuple[float, ...]
    close: Tuple[float, ...]
    turnover_usd: Tuple[float, ...]
    oi_contracts: Tuple[float, ...]
    premium_close: Tuple[float, ...]


@dataclass(frozen=True)
class BreakoutOverlayCandidate:
    symbol: str
    close: float
    prior_14d_high: float
    breakout_bps: float
    oi_chg_7d_coin: float
    oi_usd: float
    turn_24h_usd: float
    prem_24h_bps: float


@dataclass(frozen=True)
class BreakoutOverlayEvaluation:
    bar_ts_ms: int
    bar_close_utc: str
    btc_close: float
    btc_ema20d: float
    btc_regime_ok: bool
    eligible_symbol_count: int
    candidates: Tuple[BreakoutOverlayCandidate, ...]


def compute_ema_tail(values: Sequence[float], span: int) -> Optional[float]:
    """Compute strictly causal EMA(span) seeded by first `span` finite positive values."""
    if span <= 0 or len(values) < span:
        return None
    finite_vals = [float(x) for x in values if _is_pos_finite(x)]
    if len(finite_vals) < span:
        return None
    alpha = 2.0 / (span + 1.0)
    ema = sum(finite_vals[:span]) / float(span)
    for x in finite_vals[span:]:
        ema = alpha * x + (1.0 - alpha) * ema
    return ema


def evaluate_4h_breakout_overlay(
    btc_series: Bar4hOverlaySeries,
    alt_series_by_symbol: Mapping[str, Bar4hOverlaySeries],
    profile: StrategyProfile,
    expected_bar_ts_ms: Optional[int] = None,
    excluded_symbols: Collection[str] = (),
    cooldown_symbols: Collection[str] = (),
    tradable_symbols: Optional[Collection[str]] = None,
    min_valid_alt_symbols: int = 25,
) -> BreakoutOverlayEvaluation:
    """Evaluate closed 4h bars for Engine 3A spot-led demon-coin OI breakout long overlay."""
    if not is_dual_sleeve_breakout_profile(profile):
        raise ValueError(f"profile {profile.value} does not enable 4h breakout overlay")
    params: DualSleeveBreakoutOverlayParams = dual_sleeve_breakout_params(profile)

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
    btc_ema = compute_ema_tail(btc_series.close, params.btc_ema_bars)
    if btc_ema is None or not _is_pos_finite(btc_ema):
        raise ValueError("fail-closed: unable to compute BTCUSDT 20d EMA on 4h bars")
    btc_regime_ok = btc_close > btc_ema

    import datetime

    bar_close_ms = bar_ts_ms + params.bar_interval_hours * 3_600_000
    bar_close_utc = datetime.datetime.fromtimestamp(
        bar_close_ms / 1000.0, tz=datetime.timezone.utc
    ).strftime("%Y-%m-%dT%H:%M:%SZ")

    excl_set = {s.upper() for s in excluded_symbols} | {"BTCUSDT", "ETHUSDT"}
    cd_set = {s.upper() for s in cooldown_symbols}
    allowed_set = {s.upper() for s in tradable_symbols} if tradable_symbols is not None else None

    eligible_count = 0
    candidates: List[BreakoutOverlayCandidate] = []
    bars_24h = max(1, 24 // params.bar_interval_hours)
    bars_7d = max(1, (7 * 24) // params.bar_interval_hours)
    need_breakout_bars = params.breakout_lookback_bars + 1

    for sym, ds in sorted(alt_series_by_symbol.items()):
        s_up = sym.upper()
        if not is_pure_crypto_symbol(s_up) or s_up in ("BTCUSDT", "ETHUSDT"):
            continue
        n = len(ds.close)
        if n == 0 or len(ds.bar_ts_ms) != n or ds.bar_ts_ms[-1] != bar_ts_ms:
            continue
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
        if s_up in excl_set or s_up in cd_set:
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
            BreakoutOverlayCandidate(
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

    if eligible_count < min_valid_alt_symbols:
        raise ValueError(
            f"fail-closed: liquid 4h altcoin universe {eligible_count} < min {min_valid_alt_symbols}"
        )

    candidates.sort(key=lambda c: (-c.oi_chg_7d_coin, c.symbol))
    return BreakoutOverlayEvaluation(
        bar_ts_ms=bar_ts_ms,
        bar_close_utc=bar_close_utc,
        btc_close=btc_close,
        btc_ema20d=btc_ema,
        btc_regime_ok=btc_regime_ok,
        eligible_symbol_count=eligible_count,
        candidates=tuple(candidates),
    )
