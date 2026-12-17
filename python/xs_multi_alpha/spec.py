"""Frozen v1 strategy specification, Canon-40 universe, and fail-closed risk limits."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass
from enum import Enum
from typing import Dict, Tuple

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
    SOLO_CARRY7D = "solo_carry7d"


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


DEFAULT_RISK_LIMITS = RiskLimits()


def build_frozen_spec(profile: StrategyProfile = StrategyProfile.MAIN_B_ALLWEATHER_4F) -> dict:
    """Return canonical deterministic spec dictionary for hashing and envelope binding."""
    return {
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
        "risk_limits": asdict(DEFAULT_RISK_LIMITS),
    }


def spec_sha256(profile: StrategyProfile = StrategyProfile.MAIN_B_ALLWEATHER_4F) -> str:
    """Return deterministic SHA-256 hex digest of the frozen strategy specification."""
    payload = json.dumps(build_frozen_spec(profile), sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()
