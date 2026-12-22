"""Frozen Engine 3A (E2b) demon-coin spot-led multi-day coin-OI breakout specification."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass
from enum import Enum

SPEC_VERSION = "monday.demon_oi_breakout.v1"

# Non-crypto perpetuals (stables, commodities, and Bybit equity perps) excluded from dynamic scans.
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

# BTC is the regime reference and ETH is excluded so Engine 3A strictly targets altcoin demon breakouts.
MAJORS_EXCLUDED_SYMBOLS: frozenset[str] = frozenset({"BTCUSDT", "ETHUSDT"})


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


def is_eligible_altcoin_symbol(symbol: str) -> bool:
    """Return True if a Bybit USDT perpetual symbol is a pure-crypto non-BTC/ETH altcoin."""
    s = symbol.strip().upper()
    return is_pure_crypto_symbol(s) and (s not in MAJORS_EXCLUDED_SYMBOLS)


class StrategyProfile(str, Enum):
    DEMON_OI_BREAKOUT_V1 = "demon_oi_breakout_v1"
    DEMON_OI_BREAKOUT_MICRO_100 = "demon_oi_breakout_micro_100"


@dataclass(frozen=True)
class DemonBreakoutParams:
    bar_interval_hours: int = 4
    btc_ema_bars: int = 120  # 20 days of 4h bars
    min_listing_bars: int = 42  # 7 days of 4h bars
    min_turn_24h_usd: float = 5_000_000.0
    min_oi_usd: float = 1_000_000.0
    min_coin_oi_chg_7d: float = 0.30  # +30% 7d coin-denominated OI expansion
    max_prem_24h_bps: float = 0.0  # 24h avg perp-index premium <= 0 bps (spot-led)
    breakout_lookback_bars: int = 84  # 14 days of prior closed 4h bars
    max_slots: int = 4
    slot_weight: float = 0.125  # 4 x 12.5% = 50% max gross
    hard_sl_pct: float = 0.10  # -10% hard stop
    trailing_stop_pct: float = 0.20  # -20% trailing stop from peak
    max_hold_hours: int = 168  # 7 days time stop
    symbol_cooldown_hours: int = 24


DEMON_OI_BREAKOUT_V1_PARAMS = DemonBreakoutParams(
    max_slots=4,
    slot_weight=0.125,
)

DEMON_OI_BREAKOUT_MICRO_100_PARAMS = DemonBreakoutParams(
    max_slots=2,
    slot_weight=0.25,
)


def params_for_profile(profile: StrategyProfile) -> DemonBreakoutParams:
    if profile == StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100:
        return DEMON_OI_BREAKOUT_MICRO_100_PARAMS
    return DEMON_OI_BREAKOUT_V1_PARAMS


@dataclass(frozen=True)
class RiskLimits:
    max_gross_leverage: float = 0.50
    max_single_coin_weight: float = 0.15
    daily_halt_loss_pct: float = 0.05
    emergency_dd_pause_pct: float = 0.15
    max_slippage_bps: float = 40.0
    stale_data_max_age_sec: int = 900
    min_valid_universe_symbols: int = 25
    recommended_min_nav_usd: float = 1000.0


DEMON_V1_RISK_LIMITS = RiskLimits(
    max_gross_leverage=0.50,
    max_single_coin_weight=0.15,
    daily_halt_loss_pct=0.05,
    emergency_dd_pause_pct=0.15,
    max_slippage_bps=40.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=25,
    recommended_min_nav_usd=1000.0,
)

DEMON_MICRO_100_RISK_LIMITS = RiskLimits(
    max_gross_leverage=0.50,
    max_single_coin_weight=0.28,
    daily_halt_loss_pct=0.08,
    emergency_dd_pause_pct=0.18,
    max_slippage_bps=40.0,
    stale_data_max_age_sec=900,
    min_valid_universe_symbols=25,
    recommended_min_nav_usd=60.0,
)


def risk_limits_for_profile(profile: StrategyProfile) -> RiskLimits:
    if profile == StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100:
        return DEMON_MICRO_100_RISK_LIMITS
    return DEMON_V1_RISK_LIMITS


def build_frozen_spec(profile: StrategyProfile = StrategyProfile.DEMON_OI_BREAKOUT_V1) -> dict:
    params = params_for_profile(profile)
    limits = risk_limits_for_profile(profile)
    return {
        "spec_version": SPEC_VERSION,
        "profile": profile.value,
        "universe": {
            "name": "Bybit-FullMarket-Dynamic-Crypto-Altcoin-LinearPerp",
            "dynamic": True,
            "btc_regime_symbol": "BTCUSDT",
            "excluded_majors": sorted(MAJORS_EXCLUDED_SYMBOLS),
            "excluded_non_crypto": sorted(NON_CRYPTO_EXCLUDED_SYMBOLS),
        },
        "signal_params": asdict(params),
        "risk_limits": asdict(limits),
    }


def spec_sha256(profile: StrategyProfile = StrategyProfile.DEMON_OI_BREAKOUT_V1) -> str:
    payload = json.dumps(build_frozen_spec(profile), sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()
