"""Monday Deep Wick LiveSmall passive flash-wick execution runtime."""

from .spec import (
    CANONICAL_UNIVERSE_36,
    MARKET_REF_SYMBOL,
    SPEC_VERSION,
    DeepWickSpec,
    ExecutionMode,
    StrategyProfile,
    canonical_spec_dict,
    spec_for_profile,
    spec_sha256,
)

__all__ = [
    "CANONICAL_UNIVERSE_36",
    "DeepWickSpec",
    "ExecutionMode",
    "MARKET_REF_SYMBOL",
    "SPEC_VERSION",
    "StrategyProfile",
    "canonical_spec_dict",
    "spec_for_profile",
    "spec_sha256",
]
