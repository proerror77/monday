"""Deterministic pure-stdlib 4-alpha signal and target-weight engine.

All calculations operate strictly on CLOSED UTC daily bars (<= yesterday 23:59:59 UTC).
Zero third-party dependencies (pure Python stdlib) so CI and production hosts run identically.
"""

from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Collection, Dict, List, Mapping, Optional, Sequence, Tuple

from .spec import (
    MICRO_10C_EXCLUDED_SYMBOLS,
    MICRO_10C_HYSTERESIS,
    MICRO_10C_TARGET_GROSS,
    MICRO_10C_TOP_K,
    RiskLimits,
    StrategyProfile,
    is_micro_10c_profile,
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


def _rebalance_dollar_neutral_legs(
    weights: Mapping[str, float],
    single_coin_cap: float,
) -> Dict[str, float]:
    """Re-equalize long and short leg totals while enforcing single_coin_cap (no-op if already balanced)."""
    loc = {s: float(w) for s, w in weights.items()}
    l_sum = sum(w for w in loc.values() if w > 0.0)
    s_sum = sum(-w for w in loc.values() if w < 0.0)
    if abs(l_sum - s_sum) <= 1e-9 and l_sum <= 0.5 + 1e-9 and s_sum <= 0.5 + 1e-9:
        return loc
    n_l = sum(1 for w in loc.values() if w > 0.0)
    n_s = sum(1 for w in loc.values() if w < 0.0)
    target_leg = min(0.5, n_l * single_coin_cap, n_s * single_coin_cap)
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
) -> Dict[str, float]:
    """Select concentrated equal-weight dollar-neutral Top-5L+5S portfolio with rank hysteresis.

    Excludes high-minOrderQty majors (BTC/ETH/BNB/LTC) and any symbol failing live lotSize /
    minNotional verification at current NAV (`tradable_symbols`), and fails closed unless a
    complete 5-Long + 5-Short balanced portfolio can be formed.
    """
    excluded = frozenset(MICRO_10C_EXCLUDED_SYMBOLS)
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


def compute_target_weights(
    series_by_symbol: Mapping[str, DailySeries],
    profile: StrategyProfile,
    prev_ema_weights_a: Optional[Mapping[str, float]] = None,
    prev_ema_weights_tsmom: Optional[Mapping[str, float]] = None,
    prev_live_weights: Optional[Mapping[str, float]] = None,
    apply_deadband: bool = True,
    limits: Optional[RiskLimits] = None,
    tradable_symbols: Optional[Collection[str]] = None,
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
        )
    else:
        target = dict(ema_w_a)

    # Apply deadband only when we have an existing live position vector (never on cold start).
    if apply_deadband and prev_live_weights is not None and eff_limits.deadband_min_delta_w > 0.0:
        for s in symbols:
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
