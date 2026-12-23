"""Read-only Polymarket NBA Shadow settlement, replay, and historical backtest engine."""

from .spec import (
    EXECUTION_MODE,
    SPEC_VERSION,
    NbaBacktestSpec,
    american_moneyline_to_raw_prob,
    build_kalshi_nba_event_ticker,
    canonical_jcs_string,
    compute_fair_prob_l2,
    compute_fractional_kelly_usd,
    devig_two_way_moneylines,
    logit,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
    sigmoid,
)

__all__ = [
    "EXECUTION_MODE",
    "SPEC_VERSION",
    "NbaBacktestSpec",
    "american_moneyline_to_raw_prob",
    "build_kalshi_nba_event_ticker",
    "canonical_jcs_string",
    "compute_fair_prob_l2",
    "compute_fractional_kelly_usd",
    "devig_two_way_moneylines",
    "logit",
    "normalize_espn_team_abbr",
    "polymarket_v2_taker_fee_per_share",
    "sha256_jcs_value",
    "sigmoid",
]
