"""Standalone cross-sectional multi-alpha Shadow / LiveSmall runtime (ADR-0006)."""

from .spec import SPEC_VERSION, StrategyProfile, build_frozen_spec, spec_sha256

__all__ = ["SPEC_VERSION", "StrategyProfile", "build_frozen_spec", "spec_sha256"]
