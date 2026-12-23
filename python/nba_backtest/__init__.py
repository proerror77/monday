"""Read-only Polymarket NBA Shadow settlement, replay, and historical backtest engine."""

from .alpha_study import (
    ALPHA_DATASET_SCHEMA,
    ALPHA_REPORT_SCHEMA,
    fetch_outer_loop_alpha_dataset,
    run_outer_loop_alpha_study,
)
from .inplay import (
    INPLAY_DATA_FIDELITY,
    InPlayModelSpec,
    compute_inplay_fair_prob_l2,
    compute_stern_gabel_redner_prob,
    extract_dead_ball_checkpoints,
    fetch_historical_inplay_dataset,
    run_inplay_backtest,
)
from .kalshi_study import (
    KALSHI_STUDY_FIDELITY,
    fetch_kalshi_inplay_study_dataset,
    run_kalshi_inplay_falsification_study,
)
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
    "ALPHA_DATASET_SCHEMA",
    "ALPHA_REPORT_SCHEMA",
    "EXECUTION_MODE",
    "INPLAY_DATA_FIDELITY",
    "InPlayModelSpec",
    "KALSHI_STUDY_FIDELITY",
    "SPEC_VERSION",
    "NbaBacktestSpec",
    "american_moneyline_to_raw_prob",
    "build_kalshi_nba_event_ticker",
    "canonical_jcs_string",
    "compute_fair_prob_l2",
    "compute_fractional_kelly_usd",
    "compute_inplay_fair_prob_l2",
    "compute_stern_gabel_redner_prob",
    "devig_two_way_moneylines",
    "extract_dead_ball_checkpoints",
    "fetch_historical_inplay_dataset",
    "fetch_kalshi_inplay_study_dataset",
    "fetch_outer_loop_alpha_dataset",
    "logit",
    "normalize_espn_team_abbr",
    "polymarket_v2_taker_fee_per_share",
    "run_inplay_backtest",
    "run_kalshi_inplay_falsification_study",
    "run_outer_loop_alpha_study",
    "sha256_jcs_value",
    "sigmoid",
]
