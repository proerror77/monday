"""Immutable strategy specification and risk contracts for Deep Wick LiveSmall."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass
from enum import Enum
from typing import Dict, Tuple

SPEC_VERSION = "monday.deep_wick_live.v1"
MARKET_REF_SYMBOL = "BTCUSDT"

# 36 actively traded Bybit V5 linear USDT perpetuals (excluding BTCUSDT and ETHUSDT)
# verified against live Bybit instruments: minOrderQty * mid <= $6.57 and 24h turnover >= $3M.
CANONICAL_UNIVERSE_36: Tuple[str, ...] = (
    "1000PEPEUSDT",
    "AAVEUSDT",
    "ADAUSDT",
    "APTUSDT",
    "ARBUSDT",
    "ATOMUSDT",
    "AVAXUSDT",
    "BCHUSDT",
    "BNBUSDT",
    "DOGEUSDT",
    "DOTUSDT",
    "ENAUSDT",
    "FARTCOINUSDT",
    "FILUSDT",
    "HYPEUSDT",
    "INJUSDT",
    "JUPUSDT",
    "LINKUSDT",
    "LTCUSDT",
    "MEMEUSDT",
    "NEARUSDT",
    "ONDOUSDT",
    "OPUSDT",
    "PENGUUSDT",
    "SOLUSDT",
    "STRKUSDT",
    "SUIUSDT",
    "TAOUSDT",
    "TIAUSDT",
    "TRUMPUSDT",
    "UNIUSDT",
    "WIFUSDT",
    "WLDUSDT",
    "XMRUSDT",
    "XRPUSDT",
    "ZECUSDT",
)


class ExecutionMode(str, Enum):
    SHADOW = "shadow"
    LIVE_SMALL = "live_small"


class StrategyProfile(str, Enum):
    # Option 2 (default active): highest breakeven trade count on ~$96.5 account
    DEEP_WICK_180_MICRO = "deep_wick_180_micro"
    # Option 1 (conservative): deeper -200bp wick, smaller $35 clip
    DEEP_WICK_200_MICRO = "deep_wick_200_micro"
    # Stepped 3x scale (~$300 capital, $135 clip, -$15/day halt)
    DEEP_WICK_180_3X = "deep_wick_180_3x"
    # Leveraged 3x clip on ~$100 capital ($135 clip, max 2 concurrent = $270 / ~2.7x lev, -$10/day halt)
    DEEP_WICK_180_3X_LEV = "deep_wick_180_3x_lev"
    # Stepped 5x scale (~$500 capital, $225 clip, -$25/day halt)
    DEEP_WICK_180_5X = "deep_wick_180_5x"


@dataclass(frozen=True)
class DeepWickSpec:
    profile: str
    depth_bps: float
    trigger_arm_bps: float
    tp_bps: float
    catastrophic_sl_bps: float
    ttl_seconds: int
    quote_ttl_seconds: int
    symbol_cooldown_seconds: int
    clip_usd: float
    max_concurrent: int
    daily_new_entry_halt_usd: float
    emergency_daily_loss_usd: float
    emergency_account_dd_pct: float
    max_order_usd_cap: float
    max_slippage_bps: float
    max_entry_spread_bps: float
    min_nav_usd: float
    max_nav_usd: float
    ws_stale_ms: int
    ticker_stale_ms: int
    anchor_max_age_ms: int
    cb_btc_r15m_bps: float
    cb_btc_r60m_bps: float
    cb_cs_frac_down_15m: float
    cb_cs_med_r15m_bps: float
    cb_wick_drop_bps: float
    cb_wick_count_15m: int
    cb_cooldown_seconds: int
    min_warmup_bars: int
    min_ready_universe_symbols: int
    market_ref_symbol: str = MARKET_REF_SYMBOL
    universe: Tuple[str, ...] = CANONICAL_UNIVERSE_36


_SPECS: Dict[StrategyProfile, DeepWickSpec] = {
    StrategyProfile.DEEP_WICK_180_MICRO: DeepWickSpec(
        profile=StrategyProfile.DEEP_WICK_180_MICRO.value,
        depth_bps=180.0,
        trigger_arm_bps=105.0,
        tp_bps=180.0,
        catastrophic_sl_bps=800.0,
        ttl_seconds=3600,
        quote_ttl_seconds=60,
        symbol_cooldown_seconds=3600,
        clip_usd=45.0,
        max_concurrent=3,
        daily_new_entry_halt_usd=5.0,
        emergency_daily_loss_usd=15.0,
        emergency_account_dd_pct=0.25,
        max_order_usd_cap=55.0,
        max_slippage_bps=35.0,
        max_entry_spread_bps=60.0,
        min_nav_usd=50.0,
        max_nav_usd=2000.0,
        ws_stale_ms=15_000,
        ticker_stale_ms=30_000,
        anchor_max_age_ms=180_000,
        cb_btc_r15m_bps=-150.0,
        cb_btc_r60m_bps=-250.0,
        cb_cs_frac_down_15m=0.90,
        cb_cs_med_r15m_bps=-80.0,
        cb_wick_drop_bps=-120.0,
        cb_wick_count_15m=8,
        cb_cooldown_seconds=3600,
        min_warmup_bars=65,
        min_ready_universe_symbols=24,
    ),
    StrategyProfile.DEEP_WICK_200_MICRO: DeepWickSpec(
        profile=StrategyProfile.DEEP_WICK_200_MICRO.value,
        depth_bps=200.0,
        trigger_arm_bps=120.0,
        tp_bps=200.0,
        catastrophic_sl_bps=800.0,
        ttl_seconds=3600,
        quote_ttl_seconds=60,
        symbol_cooldown_seconds=3600,
        clip_usd=35.0,
        max_concurrent=3,
        daily_new_entry_halt_usd=5.0,
        emergency_daily_loss_usd=15.0,
        emergency_account_dd_pct=0.25,
        max_order_usd_cap=45.0,
        max_slippage_bps=35.0,
        max_entry_spread_bps=60.0,
        min_nav_usd=50.0,
        max_nav_usd=2000.0,
        ws_stale_ms=15_000,
        ticker_stale_ms=30_000,
        anchor_max_age_ms=180_000,
        cb_btc_r15m_bps=-150.0,
        cb_btc_r60m_bps=-250.0,
        cb_cs_frac_down_15m=0.90,
        cb_cs_med_r15m_bps=-80.0,
        cb_wick_drop_bps=-120.0,
        cb_wick_count_15m=8,
        cb_cooldown_seconds=3600,
        min_warmup_bars=65,
        min_ready_universe_symbols=24,
    ),
    StrategyProfile.DEEP_WICK_180_3X: DeepWickSpec(
        profile=StrategyProfile.DEEP_WICK_180_3X.value,
        depth_bps=180.0,
        trigger_arm_bps=105.0,
        tp_bps=180.0,
        catastrophic_sl_bps=800.0,
        ttl_seconds=3600,
        quote_ttl_seconds=60,
        symbol_cooldown_seconds=3600,
        clip_usd=135.0,
        max_concurrent=3,
        daily_new_entry_halt_usd=15.0,
        emergency_daily_loss_usd=45.0,
        emergency_account_dd_pct=0.25,
        max_order_usd_cap=165.0,
        max_slippage_bps=35.0,
        max_entry_spread_bps=60.0,
        min_nav_usd=200.0,
        max_nav_usd=2000.0,
        ws_stale_ms=15_000,
        ticker_stale_ms=30_000,
        anchor_max_age_ms=180_000,
        cb_btc_r15m_bps=-150.0,
        cb_btc_r60m_bps=-250.0,
        cb_cs_frac_down_15m=0.90,
        cb_cs_med_r15m_bps=-80.0,
        cb_wick_drop_bps=-120.0,
        cb_wick_count_15m=8,
        cb_cooldown_seconds=3600,
        min_warmup_bars=65,
        min_ready_universe_symbols=24,
    ),
    StrategyProfile.DEEP_WICK_180_3X_LEV: DeepWickSpec(
        profile=StrategyProfile.DEEP_WICK_180_3X_LEV.value,
        depth_bps=180.0,
        trigger_arm_bps=105.0,
        tp_bps=180.0,
        catastrophic_sl_bps=800.0,
        ttl_seconds=3600,
        quote_ttl_seconds=60,
        symbol_cooldown_seconds=3600,
        clip_usd=135.0,
        max_concurrent=2,
        daily_new_entry_halt_usd=10.0,
        emergency_daily_loss_usd=20.0,
        emergency_account_dd_pct=0.25,
        max_order_usd_cap=165.0,
        max_slippage_bps=35.0,
        max_entry_spread_bps=60.0,
        min_nav_usd=60.0,
        max_nav_usd=2000.0,
        ws_stale_ms=15_000,
        ticker_stale_ms=30_000,
        anchor_max_age_ms=180_000,
        cb_btc_r15m_bps=-150.0,
        cb_btc_r60m_bps=-250.0,
        cb_cs_frac_down_15m=0.90,
        cb_cs_med_r15m_bps=-80.0,
        cb_wick_drop_bps=-120.0,
        cb_wick_count_15m=8,
        cb_cooldown_seconds=3600,
        min_warmup_bars=65,
        min_ready_universe_symbols=24,
    ),
    StrategyProfile.DEEP_WICK_180_5X: DeepWickSpec(
        profile=StrategyProfile.DEEP_WICK_180_5X.value,
        depth_bps=180.0,
        trigger_arm_bps=105.0,
        tp_bps=180.0,
        catastrophic_sl_bps=800.0,
        ttl_seconds=3600,
        quote_ttl_seconds=60,
        symbol_cooldown_seconds=3600,
        clip_usd=225.0,
        max_concurrent=3,
        daily_new_entry_halt_usd=25.0,
        emergency_daily_loss_usd=75.0,
        emergency_account_dd_pct=0.25,
        max_order_usd_cap=275.0,
        max_slippage_bps=35.0,
        max_entry_spread_bps=60.0,
        min_nav_usd=350.0,
        max_nav_usd=3000.0,
        ws_stale_ms=15_000,
        ticker_stale_ms=30_000,
        anchor_max_age_ms=180_000,
        cb_btc_r15m_bps=-150.0,
        cb_btc_r60m_bps=-250.0,
        cb_cs_frac_down_15m=0.90,
        cb_cs_med_r15m_bps=-80.0,
        cb_wick_drop_bps=-120.0,
        cb_wick_count_15m=8,
        cb_cooldown_seconds=3600,
        min_warmup_bars=65,
        min_ready_universe_symbols=24,
    ),
}


def spec_for_profile(profile: StrategyProfile) -> DeepWickSpec:
    return _SPECS[profile]


def canonical_spec_dict(profile: StrategyProfile) -> Dict[str, object]:
    raw = asdict(spec_for_profile(profile))
    raw["spec_version"] = SPEC_VERSION
    raw["universe"] = list(spec_for_profile(profile).universe)
    return raw


def spec_sha256(profile: StrategyProfile) -> str:
    payload = json.dumps(
        canonical_spec_dict(profile), sort_keys=True, separators=(",", ":")
    ).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()
