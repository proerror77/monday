"""Standalone Engine 3A demon-coin spot-led multi-day coin-OI breakout runtime (pure stdlib)."""

from .spec import SPEC_VERSION, StrategyProfile, build_frozen_spec, spec_sha256

__all__ = [
    "SPEC_VERSION",
    "StrategyProfile",
    "build_frozen_spec",
    "spec_sha256",
]
