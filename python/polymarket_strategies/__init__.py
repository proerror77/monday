"""Read-only Polymarket quantitative strategy research & shadow engines (ZERO REAL MONEY).

Contains:
- `crypto_vol_surface`: Cross-venue Polymarket BTC/ETH binary & one-touch options surface
  priced against Deribit live model-free Breeden-Litzenberger (`-dC/dK`) & BGK-corrected
  one-touch barriers, plus cross-event structural parity checks.
- `shock_gated_mm`: Strict-PIT 0-fee Avellaneda-Stoikov two-sided market-making replay engine
  with dead-ball / shock-shield gating, strict 1-cent trade-through fills, and ungated A/B control.
"""

from .crypto_vol_replay import (
    CRYPTO_VOL_REPLAY_SCHEMA,
    replay_crypto_vol_tape,
)
from .crypto_vol_surface import (
    CRYPTO_VOL_SURFACE_SCHEMA,
    bgk_one_touch_prob,
    breeden_litzenberger_digital_prob,
    evaluate_crypto_leg_against_deribit,
    scan_live_crypto_vol_surface,
)
from .shock_gated_mm import (
    SHOCK_GATED_MM_SCHEMA,
    ShockGatedMMSpec,
    replay_combinatorial_tape_mm,
    replay_nba_tape_mm,
)

__all__ = [
    "CRYPTO_VOL_REPLAY_SCHEMA",
    "CRYPTO_VOL_SURFACE_SCHEMA",
    "SHOCK_GATED_MM_SCHEMA",
    "ShockGatedMMSpec",
    "bgk_one_touch_prob",
    "breeden_litzenberger_digital_prob",
    "evaluate_crypto_leg_against_deribit",
    "replay_combinatorial_tape_mm",
    "replay_crypto_vol_tape",
    "replay_nba_tape_mm",
    "scan_live_crypto_vol_surface",
]
