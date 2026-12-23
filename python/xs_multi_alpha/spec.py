"""Frozen v1 strategy specification, Canon-40 universe, and fail-closed risk limits."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass
from enum import Enum
from typing import Dict, Optional, Tuple

SPEC_VERSION = "monday.xs_multi_alpha.v1"

# Pre-2024-07 established liquid USDT perpetuals (zero 2026 survivorship bias).
CANON_40_SYMBOLS: Tuple[str, ...] = (
    "BTCUSDT",
    "ETHUSDT",
    "SOLUSDT",
    "BNBUSDT",
    "XRPUSDT",
    "DOGEUSDT",
    "ADAUSDT",
    "AVAXUSDT",
    "LINKUSDT",
    "LTCUSDT",
    "BCHUSDT",
    "DOTUSDT",
    "UNIUSDT",
    "AAVEUSDT",
    "NEARUSDT",
    "APTUSDT",
    "ARBUSDT",
    "OPUSDT",
    "SUIUSDT",
    "INJUSDT",
    "TIAUSDT",
    "FILUSDT",
    "ATOMUSDT",
    "ETCUSDT",
    "XLMUSDT",
    "HBARUSDT",
    "ALGOUSDT",
    "ICPUSDT",
    "VETUSDT",
    "RUNEUSDT",
    "STXUSDT",
    "IMXUSDT",
    "LDOUSDT",
    "GRTUSDT",
    "SANDUSDT",
    "GALAUSDT",
    "DYDXUSDT",
    "1000PEPEUSDT",
    "1000SHIBUSDT",
    "WIFUSDT",
)

# Canonical -> Bybit V5 linear contract symbol mapping (verified via instruments-info).
BYBIT_SYMBOL_MAP: Dict[str, str] = {
    sym: ("SHIB1000USDT" if sym == "1000SHIBUSDT" else sym) for sym in CANON_40_SYMBOLS
}

# Canonical -> Binance USD-M Futures symbol mapping.
BINANCE_SYMBOL_MAP: Dict[str, str] = {sym: sym for sym in CANON_40_SYMBOLS}


class StrategyProfile(str, Enum):
    MAIN_A_SIGNALNET_3F = "main_a_signalnet_3f"
    MAIN_B_ALLWEATHER_4F = "main_b_allweather_4f"
    MAIN_B_MICRO_10C = "main_b_micro_10c"
    MAIN_B_MICRO_10C_3X = "main_b_micro_10c_3x"
    SOLO_CARRY7D = "solo_carry7d"
    FULL_MARKET_OI_MOM_V1 = "full_market_oi_mom_v1"
    FULL_MARKET_OI_MOM_MICRO_100 = "full_market_oi_mom_micro_100"
    FULL_MARKET_DUAL_SLEEVE_V1 = "full_market_dual_sleeve_v1"
    FULL_MARKET_DUAL_SLEEVE_MICRO_100 = "full_market_dual_sleeve_micro_100"


# Non-crypto perpetuals (stables, commodities, and Bybit equity perps) excluded from dynamic full-market scans.
NON_CRYPTO_EXCLUDED_SYMBOLS: frozenset[str] = frozenset(
    {
        "USDCUSDT",
        "USDEUSDT",
        "FDUSDUSDT",
        "USD1USDT",
        "EURUSDT",
        "PAXGUSDT",
        "XAUTUSDT",
        "TUSDUSDT",
        "PYUSDUSDT",
        "RLUSDUSDT",
        "USDGUSDT",
        "SKHYNIXUSDT",
        "MSTRUSDT",
        "NVDAUSDT",
        "TSLAUSDT",
        "AAPLUSDT",
        "QQQUSDT",
        "CRCLUSDT",
        "GOOGLUSDT",
        "SAMSUNGUSDT",
        "TQQQUSDT",
        "METAUSDT",
        "AMZNUSDT",
    }
)


def is_pure_crypto_symbol(symbol: str) -> bool:
    """Return True if a Bybit USDT perpetual symbol represents a crypto asset."""
    s = symbol.strip().upper()
    if not s.endswith("USDT"):
        return False
    if s in NON_CRYPTO_EXCLUDED_SYMBOLS:
        return False
    if "STOCK" in s:
        return False
    return True


@dataclass(frozen=True)
class FullMarketOiMomParams:
    top_k_per_side: int
    rebalance_cadence_days: int
    min_turn_24h_usd: float
    min_oi_usd: float
    short_fr24_floor_bps: float
    target_gross_leverage: float
    short_oi_7d_cap: Optional[float] = 0.25
    lookback_days: int = 40
    vol_zscore_penalty: float = 0.0
    long_r7_floor: Optional[float] = None
    long_oi_7d_floor: Optional[float] = None
    long_prem_cap_bps: Optional[float] = None
    long_fr24_cap_bps: Optional[float] = None


FULL_MARKET_OI_MOM_V1_PARAMS = FullMarketOiMomParams(
    top_k_per_side=15,
    rebalance_cadence_days=7,
    min_turn_24h_usd=5_000_000.0,
    min_oi_usd=1_000_000.0,
    short_fr24_floor_bps=-10.0,
    target_gross_leverage=1.0,
    short_oi_7d_cap=0.25,
)

FULL_MARKET_OI_MOM_MICRO_100_PARAMS = FullMarketOiMomParams(
    top_k_per_side=5,
    rebalance_cadence_days=7,
    min_turn_24h_usd=5_000_000.0,
    min_oi_usd=1_000_000.0,
    short_fr24_floor_bps=-10.0,
    target_gross_leverage=0.94,
    short_oi_7d_cap=0.25,
)

FULL_MARKET_DUAL_SLEEVE_V1_PARAMS = FullMarketOiMomParams(
    top_k_per_side=15,
    rebalance_cadence_days=7,
    min_turn_24h_usd=5_000_000.0,
    min_oi_usd=1_000_000.0,
    short_fr24_floor_bps=-10.0,
    target_gross_leverage=0.96,
    short_oi_7d_cap=0.25,
)

FULL_MARKET_DUAL_SLEEVE_MICRO_100_PARAMS = FullMarketOiMomParams(
    top_k_per_side=5,
    rebalance_cadence_days=7,
    min_turn_24h_usd=5_000_000.0,
    min_oi_usd=1_000_000.0,
    short_fr24_floor_bps=-10.0,
    target_gross_leverage=0.90,
    short_oi_7d_cap=0.25,
    vol_zscore_penalty=1.0,
    long_r7_floor=-0.10,
    long_oi_7d_floor=-0.10,
    long_prem_cap_bps=5.0,
    long_fr24_cap_bps=5.0,
)


@dataclass(frozen=True)
class DualSleeveBreakoutOverlayParams:
    """Engine 3A 4h spot-led demon-coin OI breakout long overlay parameters."""

    bar_interval_hours: int = 4
    btc_ema_bars: int = 120
    min_listing_bars: int = 42
    min_turn_24h_usd: float = 5_000_000.0
    min_oi_usd: float = 1_000_000.0
    min_coin_oi_chg_7d: float = 0.30
    max_prem_24h_bps: float = 0.0
    breakout_lookback_bars: int = 84
    max_slots: int = 4
    slot_weight: float = 0.12
    hard_sl_pct: float = 0.10
    trailing_stop_pct: float = 0.20
    max_hold_hours: int = 168
    symbol_cooldown_hours: int = 24


DUAL_SLEEVE_BREAKOUT_V1_PARAMS = DualSleeveBreakoutOverlayParams(
    max_slots=4,
    slot_weight=0.12,
)

DUAL_SLEEVE_BREAKOUT_MICRO_100_PARAMS = DualSleeveBreakoutOverlayParams(
    max_slots=2,
    slot_weight=0.24,
)


def is_dual_sleeve_breakout_profile(profile: StrategyProfile) -> bool:
    """Return True for unified single-account Sleeve-A (XS OI+Mom) + Sleeve-B (4h Demon Breakout) profiles."""
    return profile in (
        StrategyProfile.FULL_MARKET_DUAL_SLEEVE_V1,
        StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100,
    )


def dual_sleeve_breakout_params(profile: StrategyProfile) -> DualSleeveBreakoutOverlayParams:
    """Return frozen 4h breakout overlay contract for a dual-sleeve profile."""
    if profile == StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100:
        return DUAL_SLEEVE_BREAKOUT_MICRO_100_PARAMS
    return DUAL_SLEEVE_BREAKOUT_V1_PARAMS


def is_full_market_oi_mom_profile(profile: StrategyProfile) -> bool:
    """Return True for Engine 3C full-market survivorship-free OI + Momentum + Premium (incl. dual-sleeve) profiles."""
    return profile in (
        StrategyProfile.FULL_MARKET_OI_MOM_V1,
        StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100,
        StrategyProfile.FULL_MARKET_DUAL_SLEEVE_V1,
        StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100,
    )


def full_market_oi_mom_params(profile: StrategyProfile) -> FullMarketOiMomParams:
    """Return frozen parameter contract for a full-market OI+Momentum+Premium profile."""
    if profile == StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100:
        return FULL_MARKET_OI_MOM_MICRO_100_PARAMS
    if profile == StrategyProfile.FULL_MARKET_DUAL_SLEEVE_V1:
        return FULL_MARKET_DUAL_SLEEVE_V1_PARAMS
    if profile == StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100:
        return FULL_MARKET_DUAL_SLEEVE_MICRO_100_PARAMS
    return FULL_MARKET_OI_MOM_V1_PARAMS


# Micro-capital 10-coin concentrated parameters (excludes high first-valid-lot majors
# BTC/ETH/BNB/LTC whose qtyStep*price or minOrderQty exceeds $8 so all 36 remaining Canon-40
# coins clear Bybit's $5 minNotional cleanly even at the $70 NAV floor).
MICRO_10C_EXCLUDED_SYMBOLS: Tuple[str, ...] = ("BTCUSDT", "ETHUSDT", "BNBUSDT", "LTCUSDT")
MICRO_10C_TOP_K: int = 5
MICRO_10C_HYSTERESIS: int = 2
MICRO_10C_TARGET_GROSS: float = 0.94
MICRO_10C_3X_TARGET_GROSS: float = 2.82


def is_micro_10c_profile(profile: StrategyProfile) -> bool:
    """Return True for concentrated 10-coin micro profiles (1x or 3x)."""
    return profile in (StrategyProfile.MAIN_B_MICRO_10C, StrategyProfile.MAIN_B_MICRO_10C_3X)


def micro_10c_target_gross(profile: StrategyProfile) -> float:
    """Return target gross leverage for a micro-10c profile (with drift cushion under max_gross)."""
    if profile == StrategyProfile.MAIN_B_MICRO_10C_3X:
        return MICRO_10C_3X_TARGET_GROSS
    return MICRO_10C_TARGET_GROSS


@dataclass(frozen=True)
class RiskLimits:
    max_gross_leverage: float = 1.0
    max_single_coin_weight: float = 0.12
    cs_single_coin_cap: float = 0.10
    tsmom_single_coin_cap: float = 0.15
    single_coin_intraday_hard_stop_pct: float = 0.25
    portfolio_intraday_emergency_halve_dd_pct: float = 0.05
    portfolio_hard_kill_switch_dd_pct: float = 0.10
    max_slippage_bps: float = 25.0
    stale_data_max_age_sec: int = 900
    min_valid_universe_symbols: int = 24
    deadband_min_delta_w: float = 0.01
    ema_smoothing: float = 0.50
    recommended_min_nav_usd: float = 2000.0
    single_coin_hard_stop_short_only: bool = False
    emergency_max_slippage_bps: Optional[float] = None
    long_single_coin_intraday_hard_stop_pct: Optional[float] = None


DEFAULT_RISK_LIMITS = RiskLimits()

MICRO_10C_RISK_LIMITS = RiskLimits(
    max_gross_leverage=1.0,
    max_single_coin_weight=0.12,
    cs_single_coin_cap=0.10,
    tsmom_single_coin_cap=0.15,
    single_coin_intraday_hard_stop_pct=0.25,
    portfolio_intraday_emergency_halve_dd_pct=0.06,
    portfolio_hard_kill_switch_dd_pct=0.15,
    max_slippage_bps=25.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=24,
    deadband_min_delta_w=0.015,
    ema_smoothing=0.50,
    recommended_min_nav_usd=70.0,
)

MICRO_10C_3X_RISK_LIMITS = RiskLimits(
    max_gross_leverage=3.0,
    max_single_coin_weight=0.36,
    cs_single_coin_cap=0.10,
    tsmom_single_coin_cap=0.15,
    single_coin_intraday_hard_stop_pct=0.20,
    portfolio_intraday_emergency_halve_dd_pct=0.12,
    portfolio_hard_kill_switch_dd_pct=0.25,
    max_slippage_bps=25.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=24,
    deadband_min_delta_w=0.03,
    ema_smoothing=0.50,
    recommended_min_nav_usd=50.0,
)

FULL_MARKET_OI_MOM_RISK_LIMITS = RiskLimits(
    max_gross_leverage=1.0,
    max_single_coin_weight=0.10,
    cs_single_coin_cap=0.08,
    tsmom_single_coin_cap=0.0,
    single_coin_intraday_hard_stop_pct=0.35,
    portfolio_intraday_emergency_halve_dd_pct=0.06,
    portfolio_hard_kill_switch_dd_pct=0.15,
    max_slippage_bps=35.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=40,
    deadband_min_delta_w=0.008,
    ema_smoothing=1.0,
    recommended_min_nav_usd=1500.0,
    single_coin_hard_stop_short_only=True,
    emergency_max_slippage_bps=120.0,
)

FULL_MARKET_OI_MOM_MICRO_RISK_LIMITS = RiskLimits(
    max_gross_leverage=1.0,
    max_single_coin_weight=0.14,
    cs_single_coin_cap=0.12,
    tsmom_single_coin_cap=0.0,
    single_coin_intraday_hard_stop_pct=0.35,
    portfolio_intraday_emergency_halve_dd_pct=0.06,
    portfolio_hard_kill_switch_dd_pct=0.15,
    max_slippage_bps=35.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=40,
    deadband_min_delta_w=0.015,
    ema_smoothing=1.0,
    recommended_min_nav_usd=70.0,
    single_coin_hard_stop_short_only=True,
    emergency_max_slippage_bps=120.0,
)

FULL_MARKET_DUAL_SLEEVE_RISK_LIMITS = RiskLimits(
    max_gross_leverage=1.50,
    max_single_coin_weight=0.15,
    cs_single_coin_cap=0.08,
    tsmom_single_coin_cap=0.0,
    single_coin_intraday_hard_stop_pct=0.35,
    portfolio_intraday_emergency_halve_dd_pct=0.07,
    portfolio_hard_kill_switch_dd_pct=0.15,
    max_slippage_bps=35.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=40,
    deadband_min_delta_w=0.008,
    ema_smoothing=1.0,
    recommended_min_nav_usd=1500.0,
    single_coin_hard_stop_short_only=True,
    emergency_max_slippage_bps=120.0,
)

FULL_MARKET_DUAL_SLEEVE_MICRO_RISK_LIMITS = RiskLimits(
    max_gross_leverage=1.46,
    max_single_coin_weight=0.28,
    cs_single_coin_cap=0.12,
    tsmom_single_coin_cap=0.0,
    single_coin_intraday_hard_stop_pct=0.35,
    portfolio_intraday_emergency_halve_dd_pct=0.07,
    portfolio_hard_kill_switch_dd_pct=0.15,
    max_slippage_bps=35.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=40,
    deadband_min_delta_w=0.015,
    ema_smoothing=1.0,
    recommended_min_nav_usd=70.0,
    single_coin_hard_stop_short_only=True,
    emergency_max_slippage_bps=120.0,
    long_single_coin_intraday_hard_stop_pct=0.12,
)


def risk_limits_for_profile(profile: StrategyProfile) -> RiskLimits:
    """Return canonical RiskLimits bound to the given strategy profile."""
    if profile == StrategyProfile.MAIN_B_MICRO_10C:
        return MICRO_10C_RISK_LIMITS
    if profile == StrategyProfile.MAIN_B_MICRO_10C_3X:
        return MICRO_10C_3X_RISK_LIMITS
    if profile == StrategyProfile.FULL_MARKET_OI_MOM_V1:
        return FULL_MARKET_OI_MOM_RISK_LIMITS
    if profile == StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100:
        return FULL_MARKET_OI_MOM_MICRO_RISK_LIMITS
    if profile == StrategyProfile.FULL_MARKET_DUAL_SLEEVE_V1:
        return FULL_MARKET_DUAL_SLEEVE_RISK_LIMITS
    if profile == StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100:
        return FULL_MARKET_DUAL_SLEEVE_MICRO_RISK_LIMITS
    return DEFAULT_RISK_LIMITS


def build_frozen_spec(profile: StrategyProfile = StrategyProfile.MAIN_B_ALLWEATHER_4F) -> dict:
    """Return canonical deterministic spec dictionary for hashing and envelope binding."""
    if is_full_market_oi_mom_profile(profile):
        fm = full_market_oi_mom_params(profile)
        fm_dict = asdict(fm)
        if fm_dict.get("vol_zscore_penalty", 0.0) == 0.0:
            fm_dict.pop("vol_zscore_penalty", None)
        for opt_k in ("long_r7_floor", "long_oi_7d_floor", "long_prem_cap_bps", "long_fr24_cap_bps"):
            if fm_dict.get(opt_k) is None:
                fm_dict.pop(opt_k, None)
        rl_dict = asdict(risk_limits_for_profile(profile))
        if rl_dict.get("long_single_coin_intraday_hard_stop_pct") is None:
            rl_dict.pop("long_single_coin_intraday_hard_stop_pct", None)
        xs_weights: Dict[str, float] = {
            "Ret30d": 1.0,
            "CoinOI7d": 0.5,
            "CoinOI1d": 0.5,
            "Premium1d": 1.0,
            "Funding3d": 1.0,
        }
        if fm.vol_zscore_penalty != 0.0:
            xs_weights["Vol14d"] = -fm.vol_zscore_penalty
        out = {
            "spec_version": SPEC_VERSION,
            "profile": profile.value,
            "universe": {
                "name": "Bybit-FullMarket-Dynamic-Crypto-LinearPerp",
                "dynamic": True,
                "excluded_non_crypto": sorted(NON_CRYPTO_EXCLUDED_SYMBOLS),
                "min_turn_24h_usd": fm.min_turn_24h_usd,
                "min_oi_usd": fm.min_oi_usd,
                "min_listing_days": 31,
            },
            "alpha_weights": {
                "full_market_xs16": xs_weights,
            },
            "full_market_oi_mom": fm_dict,
            "risk_limits": rl_dict,
        }
        if is_dual_sleeve_breakout_profile(profile):
            out["breakout_overlay"] = asdict(dual_sleeve_breakout_params(profile))
        return out
    canon_limits = asdict(risk_limits_for_profile(profile))
    if not canon_limits.get("single_coin_hard_stop_short_only", False):
        canon_limits.pop("single_coin_hard_stop_short_only", None)
    if canon_limits.get("emergency_max_slippage_bps") is None:
        canon_limits.pop("emergency_max_slippage_bps", None)
    if canon_limits.get("long_single_coin_intraday_hard_stop_pct") is None:
        canon_limits.pop("long_single_coin_intraday_hard_stop_pct", None)
    spec = {
        "spec_version": SPEC_VERSION,
        "profile": profile.value,
        "universe": {
            "name": "Canon-40-Established-Majors",
            "symbols": list(CANON_40_SYMBOLS),
            "bybit_symbol_map": BYBIT_SYMBOL_MAP,
            "binance_symbol_map": BINANCE_SYMBOL_MAP,
        },
        "alpha_weights": {
            "signalnet_3f": {
                "Carry7d_Dual": 0.50,
                "SpotLed_RetMinusOIU7": 0.30,
                "HighProx_30d": 0.20,
            },
            "allweather_4f_sleeves": {
                "signalnet_3f": 0.85,
                "TSMOM_14_30_60d": 0.15,
            },
        },
        "risk_limits": canon_limits,
    }
    if is_micro_10c_profile(profile):
        spec["micro_10c"] = {
            "excluded_symbols": list(MICRO_10C_EXCLUDED_SYMBOLS),
            "hysteresis_rank_buffer": MICRO_10C_HYSTERESIS,
            "target_gross_leverage": micro_10c_target_gross(profile),
            "top_k_per_side": MICRO_10C_TOP_K,
            "weighting": "equal_weight_dollar_neutral",
        }
    return spec


def spec_sha256(profile: StrategyProfile = StrategyProfile.MAIN_B_ALLWEATHER_4F) -> str:
    """Return deterministic SHA-256 hex digest of the frozen strategy specification."""
    payload = json.dumps(build_frozen_spec(profile), sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()
