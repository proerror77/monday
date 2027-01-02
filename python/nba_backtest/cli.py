"""CLI entrypoint for multi-league basketball (NBA, NCAAM, NCAAW) pre-game prediction, JCS hash-chained snapshot settlement, MondayV3 read-only batch projection, and NBA historical backtesting."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from .alpha_study import (
    fetch_outer_loop_alpha_dataset,
    run_outer_loop_alpha_study,
)
from .historical import fetch_historical_nba_dataset, run_historical_trade_only_backtest
from .inplay import InPlayModelSpec, fetch_historical_inplay_dataset, run_inplay_backtest
from .kalshi_study import (
    fetch_kalshi_inplay_study_dataset,
    run_kalshi_inplay_falsification_study,
)
from .prediction_dip_study import (
    fetch_season_prediction_dip_dataset,
    run_prediction_and_dip_study,
)
from .player_injury_study import (
    fetch_player_injury_study_dataset,
    run_player_injury_brier_study,
)
from .q4_ontology_study import (
    fetch_q4_ontology_dataset,
    run_q4_ontology_study,
)
from .cross_season_study import (
    export_cross_season_rapm_player_table,
    fetch_cross_season_rapm_dataset,
    run_cross_season_rapm_study,
)
from .long_gamma_study import (
    replay_l2_tape_long_gamma,
    scan_live_nba_strangle_long_gamma,
)
from .ncaa import (
    backfill_ncaa_outcomes_for_state_dir,
    check_ncaa_paths_unchanged,
    format_ncaa_prediction_table,
    parse_iso_utc_strict,
    run_ncaa_live_schedule_prediction,
    run_ncaa_walkforward_backtest_and_backfill,
    validate_ncaa_output_paths,
)
from .q4_surge_study import (
    Q4L2ReplaySpec,
    replay_l2_tape_q4_surge_file,
    run_q4_surge_study_file,
)
from .settlement import (
    extract_games_meta_from_state_dir,
    load_outcomes_json,
    resolve_live_outcomes_for_games,
    settle_shadow_state_dir,
    write_json_canonical,
)
from .spec import NbaBacktestSpec


def _write_ncaa_report_no_clock_mix(path: Path, report: dict) -> None:
    check_ncaa_paths_unchanged(path)
    if path.is_file() and path.stat().st_size > 0:
        existing = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(existing, dict):
            prev_replay = existing.get("is_replay")
            prev_mode = existing.get("clock_mode")
            new_replay = report.get("is_replay")
            new_mode = report.get("clock_mode")
            if (
                prev_replay is not None
                and new_replay is not None
                and bool(prev_replay) != bool(new_replay)
            ):
                raise ValueError(
                    f"Clock-mode mixing blocked on output_json {path}: "
                    f"existing is_replay={prev_replay} ({prev_mode!r}), new is_replay={new_replay} ({new_mode!r})"
                )
            if prev_mode and new_mode and prev_mode != new_mode:
                raise ValueError(
                    f"Clock-mode mixing blocked on output_json {path}: "
                    f"existing clock_mode={prev_mode!r}, new clock_mode={new_mode!r}"
                )
    write_json_canonical(path, report)


def _parse_slippage_bps(raw: str) -> tuple[int, ...]:
    vals = []
    for part in raw.split(","):
        s = part.strip()
        if not s:
            continue
        v = int(s)
        if v < 0:
            raise ValueError(f"slippage_bps must be >= 0, got {v}")
        vals.append(v)
    if not vals:
        raise ValueError("At least one slippage_bps value is required")
    return tuple(vals)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python -m python.nba_backtest.cli",
        description=(
            "Read-only multi-league basketball (NBA, NCAAM, NCAAW) pre-game schedule predictor, "
            "RFC-8785 JCS hash-chained snapshot settler, MondayV3 read-only batch projector, and "
            "strict-PIT NBA backtest evaluator (SHADOW_ONLY_ZERO_REAL_MONEY; "
            "rust_hft/tools/collector/src/nba_cross_market remains the NBA-scoped live Polymarket CLOB scanner)."
        ),
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_settle = sub.add_parser(
        "settle",
        help="Verify snapshots.jsonl hash-chain, settle shadow_ledger.json fills, and score Brier/PnL.",
    )
    p_settle.add_argument("--state-dir", required=True, type=Path)
    src_group = p_settle.add_mutually_exclusive_group(required=True)
    src_group.add_argument("--outcomes-json", type=Path)
    src_group.add_argument("--fetch-live-outcomes", action="store_true")
    p_settle.add_argument("--output-json", type=Path)

    p_fetch = sub.add_parser(
        "fetch-history",
        help="Fetch finalized real NBA games with strict-PIT pre-tipoff Polymarket + Kalshi data.",
    )
    p_fetch.add_argument("--start-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch.add_argument("--out", required=True, type=Path)
    p_fetch.add_argument("--tipoff-freeze-seconds", type=int, default=180)

    p_bt = sub.add_parser(
        "backtest-history",
        help="Run strict-PIT trade-only forecast & taker slippage-stress backtest on a cached dataset.",
    )
    p_bt.add_argument("--dataset", required=True, type=Path)
    p_bt.add_argument("--slippage-bps", default="50,100,150")
    p_bt.add_argument("--output-json", type=Path)

    p_fetch_ip = sub.add_parser(
        "fetch-inplay",
        help="Fetch finalized real NBA dead-ball checkpoints (halftime/quarter-break/timeout) across ESPN, Poly, and Kalshi.",
    )
    p_fetch_ip.add_argument("--start-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_ip.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_ip.add_argument("--out", required=True, type=Path)
    p_fetch_ip.add_argument("--dead-ball-buffer-secs", type=int, default=60)

    p_bt_ip = sub.add_parser(
        "backtest-inplay",
        help="Run strict-PIT dead-ball live in-play backtest (Stern/Gabel-Redner, L2 Kalshi, and control arm).",
    )
    p_bt_ip.add_argument("--dataset", required=True, type=Path)
    p_bt_ip.add_argument("--slippage-bps", default="0,50,100,150")
    p_bt_ip.add_argument("--sigma-full-pts", type=float, default=14.0)
    p_bt_ip.add_argument("--dead-ball-buffer-secs", type=int, default=60)
    p_bt_ip.add_argument("--output-json", type=Path)

    p_fetch_ks = sub.add_parser(
        "fetch-inplay-kalshi",
        help="Fetch multi-month finalized NBA scheduled intermissions with real Kalshi 1m bid/ask quotes.",
    )
    p_fetch_ks.add_argument("--start-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_ks.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_ks.add_argument("--out", required=True, type=Path)
    p_fetch_ks.add_argument("--dead-ball-buffer-secs", type=int, default=60)

    p_bt_ks = sub.add_parser(
        "backtest-inplay-kalshi",
        help="Run multi-month strict-PIT calibration & real-ask falsification study on Kalshi intermission dataset.",
    )
    p_bt_ks.add_argument("--dataset", required=True, type=Path)
    p_bt_ks.add_argument("--sigma-full-pts", type=float, default=14.0)
    p_bt_ks.add_argument("--dead-ball-buffer-secs", type=int, default=60)
    p_bt_ks.add_argument("--output-json", type=Path)

    p_fetch_alpha = sub.add_parser(
        "fetch-alpha-study",
        help="Fetch multi-month finalized NBA games for pre-game shock & halftime non-score outer-loop study.",
    )
    p_fetch_alpha.add_argument("--start-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_alpha.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_alpha.add_argument("--out", required=True, type=Path)
    p_fetch_alpha.add_argument("--min-shock-bps", type=float, default=400.0)
    p_fetch_alpha.add_argument("--dead-ball-buffer-secs", type=int, default=60)

    p_bt_alpha = sub.add_parser(
        "backtest-alpha-study",
        help="Run strict-PIT chronological OOS evaluation of pre-game shocks & halftime non-score features.",
    )
    p_bt_alpha.add_argument("--dataset", required=True, type=Path)
    p_bt_alpha.add_argument("--l2-lambda", type=float, default=10.0)
    p_bt_alpha.add_argument("--min-model-edge-bps", type=float, default=150.0)
    p_bt_alpha.add_argument("--output-json", type=Path)

    p_fetch_pd = sub.add_parser(
        "fetch-prediction-dip",
        help="Fetch full regular-season ESPN games (PIT Elo/fatigue) + Kalshi 1m quotes for prediction & dip-buy study.",
    )
    p_fetch_pd.add_argument("--season-start-date", required=True, help="YYYY-MM-DD season start")
    p_fetch_pd.add_argument("--eval-start-date", required=True, help="YYYY-MM-DD eval window start")
    p_fetch_pd.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_pd.add_argument("--out", required=True, type=Path)
    p_fetch_pd.add_argument("--dead-ball-buffer-secs", type=int, default=60)

    p_bt_pd = sub.add_parser(
        "backtest-prediction-dip",
        help="Run walk-forward NBA outcome prediction & trailing dip-buying study (taker + passive limit proxy).",
    )
    p_bt_pd.add_argument("--dataset", required=True, type=Path)
    p_bt_pd.add_argument("--min-train-games", type=int, default=80)
    p_bt_pd.add_argument("--l2-lambda", type=float, default=10.0)
    p_bt_pd.add_argument("--output-json", type=Path)

    p_fetch_pi = sub.add_parser(
        "fetch-player-injury",
        help="Fetch full-season ESPN boxscores + official 30m NBA Injury PDFs + multi-horizon Kalshi quotes.",
    )
    p_fetch_pi.add_argument("--season-start-date", required=True, help="YYYY-MM-DD season start")
    p_fetch_pi.add_argument("--eval-start-date", required=True, help="YYYY-MM-DD eval window start")
    p_fetch_pi.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_pi.add_argument("--out", required=True, type=Path)
    p_fetch_pi.add_argument("--max-workers", type=int, default=8)

    p_bt_pi = sub.add_parser(
        "backtest-player-injury",
        help="Run strict-PIT Player Rolling Impact + Official NBA Injury PDF Brier challenge vs Kalshi.",
    )
    p_bt_pi.add_argument("--dataset", required=True, type=Path)
    p_bt_pi.add_argument("--min-train-games", type=int, default=80)
    p_bt_pi.add_argument("--l2-lambda", type=float, default=15.0)
    p_bt_pi.add_argument("--output-json", type=Path)

    p_fetch_q4 = sub.add_parser(
        "fetch-q4-ontology",
        help="Fetch full-season ESPN linescores (PIT Q4 margins) + Q3 dead-ball PBP & Kalshi 1m quotes.",
    )
    p_fetch_q4.add_argument("--season-start-date", required=True, help="YYYY-MM-DD season start")
    p_fetch_q4.add_argument("--eval-start-date", required=True, help="YYYY-MM-DD eval window start")
    p_fetch_q4.add_argument("--end-date", required=True, help="YYYY-MM-DD inclusive")
    p_fetch_q4.add_argument("--out", required=True, type=Path)
    p_fetch_q4.add_argument("--dead-ball-buffer-secs", type=int, default=30)

    p_bt_q4 = sub.add_parser(
        "backtest-q4-ontology",
        help="Run walk-forward OOS evaluation of the NBA Q3->Q4 Ontology subgraph L2 model & export artifact.",
    )
    p_bt_q4.add_argument("--dataset", required=True, type=Path)
    p_bt_q4.add_argument("--min-train-games", type=int, default=80)
    p_bt_q4.add_argument("--l2-lambda", type=float, default=None)
    p_bt_q4.add_argument("--artifact-out", type=Path)
    p_bt_q4.add_argument("--output-json", type=Path)

    p_fetch_xs = sub.add_parser(
        "fetch-cross-season-rapm",
        help="Fetch 2025-26 prior season + 2026-27 eval season boxscores, Ridge RAPM, official Injury PDFs, and Kalshi quotes.",
    )
    p_fetch_xs.add_argument("--prior-season-start", default="2025-10-21", help="YYYY-MM-DD prior season start")
    p_fetch_xs.add_argument("--prior-season-end", default="2026-04-12", help="YYYY-MM-DD prior season end")
    p_fetch_xs.add_argument("--prior-train-start", default="2025-11-15", help="YYYY-MM-DD prior season training rows start")
    p_fetch_xs.add_argument("--cur-season-start", default="2026-10-18", help="YYYY-MM-DD current season start")
    p_fetch_xs.add_argument("--eval-start-date", default="2026-11-01", help="YYYY-MM-DD eval window start")
    p_fetch_xs.add_argument("--end-date", default="2026-12-22", help="YYYY-MM-DD eval window end inclusive")
    p_fetch_xs.add_argument("--out", required=True, type=Path)
    p_fetch_xs.add_argument("--pdf-cache-dir", type=Path, help="Optional disk cache directory for official NBA Injury PDFs")
    p_fetch_xs.add_argument("--max-workers", type=int, default=8)

    p_bt_xs = sub.add_parser(
        "backtest-cross-season-rapm",
        help="Evaluate 2025-26 Cross-Season Ridge RAPM + Injury PDF vs single-season control & Kalshi.",
    )
    p_bt_xs.add_argument("--dataset", required=True, type=Path)
    p_bt_xs.add_argument("--min-single-season-train", type=int, default=80)
    p_bt_xs.add_argument("--min-cross-season-train", type=int, default=200)
    p_bt_xs.add_argument("--l2-lambda", type=float, default=20.0)
    p_bt_xs.add_argument("--output-json", type=Path)

    p_exp_rapm = sub.add_parser(
        "export-rapm-table",
        help="Export RFC-8785 JCS SHA-256-sealed Cross-Season Ridge RAPM player valuation table for Rust Shadow repricing.",
    )
    p_exp_rapm.add_argument("--prior-season-start", default="2025-10-21")
    p_exp_rapm.add_argument("--prior-season-end", default="2026-04-12")
    p_exp_rapm.add_argument("--cur-season-start", default="2026-10-18")
    p_exp_rapm.add_argument("--as-of-date", required=True, help="YYYY-MM-DD inclusive cutoff")
    p_exp_rapm.add_argument("--out", required=True, type=Path)
    p_exp_rapm.add_argument("--max-workers", type=int, default=8)

    p_lg_rep = sub.add_parser(
        "long-gamma-replay",
        help="Replay a hash-chained NBA L2 tape for realized volatility & Long-Gamma Maker bracket harvesting.",
    )
    p_lg_rep.add_argument("--tape", required=True, type=Path)
    p_lg_rep.add_argument("--clip-shares", type=float, default=25.0)
    p_lg_rep.add_argument("--output-json", type=Path)

    p_lg_str = sub.add_parser(
        "long-gamma-strangle-scan",
        help="Read-only live Polymarket NBA Moneyline + Alt-Spread Score-Margin Long-Gamma strangle scanner.",
    )
    p_lg_str.add_argument("--date", required=True, help="Target NBA slate date YYYY-MM-DD")
    p_lg_str.add_argument("--clip-shares", type=float, default=25.0)
    p_lg_str.add_argument("--max-workers", type=int, default=10)
    p_lg_str.add_argument("--empirical-margins", type=Path, default=None)
    p_lg_str.add_argument("--output-json", type=Path)

    p_q4s = sub.add_parser(
        "q4-surge-study",
        help="Run strict-PIT non-garbage-time CloseQ4 & Q4 Surge multi-season study and export PIT profiles.",
    )
    p_q4s.add_argument("--dataset", required=True, type=Path)
    p_q4s.add_argument("--profiles-out", type=Path, default=None)
    p_q4s.add_argument("--output-json", type=Path)

    p_q4l2 = sub.add_parser(
        "q4-surge-l2-replay",
        help="Replay an RFC-8785 verified NBA L2 tape with Q4 Surge Specialist & Dual-Strong Rebound Shadow arms.",
    )
    p_q4l2.add_argument("--tape", required=True, type=Path)
    p_q4l2.add_argument("--profiles", required=True, type=Path)
    p_q4l2.add_argument("--outcomes-json", type=Path, default=None)
    p_q4l2.add_argument("--clip-shares", type=float, default=25.0)
    p_q4l2.add_argument("--output-json", type=Path)

    p_ncaa_pred = sub.add_parser(
        "predict-ncaa",
        help="Ingest NCAA D1 (NCAAM or NCAAW) schedule/history and emit pre-game predictions into state-dir.",
    )
    p_ncaa_pred.add_argument("--league", required=True, choices=("NCAAM", "NCAAW"))
    p_ncaa_pred.add_argument("--date", help="Single target slate date YYYY-MM-DD")
    p_ncaa_pred.add_argument("--start-date", help="Target window start date YYYY-MM-DD")
    p_ncaa_pred.add_argument("--end-date", help="Target window end date YYYY-MM-DD")
    p_ncaa_pred.add_argument("--season-start-date", default="2026-11-02", help="YYYY-MM-DD D1 season start")
    p_ncaa_pred.add_argument("--prior-season-start", help="Optional prior season start YYYY-MM-DD")
    p_ncaa_pred.add_argument("--prior-season-end", help="Optional prior season end YYYY-MM-DD")
    p_ncaa_pred.add_argument("--known-at", help="Explicit UTC ISO-8601 knownAt timestamp (default: current UTC)")
    p_ncaa_pred.add_argument("--state-dir", required=True, type=Path)
    p_ncaa_pred.add_argument("--monday-v3-out", type=Path, help="Local NCAA Research ETL snapshot path. Ontology writes are blocked.")
    p_ncaa_pred.add_argument("--output-json", type=Path)
    p_ncaa_pred.add_argument("--print-table", action="store_true", help="Print ASCII summary table before JSON")
    p_ncaa_pred.add_argument("--max-workers", type=int, default=8)

    p_ncaa_bf = sub.add_parser(
        "backfill-ncaa",
        help="Verify NCAA snapshots.jsonl hash-chain, backfill finalized D1 outcomes, and score calibration.",
    )
    p_ncaa_bf.add_argument("--state-dir", required=True, type=Path)
    ncaa_src_group = p_ncaa_bf.add_mutually_exclusive_group(required=True)
    ncaa_src_group.add_argument("--outcomes-json", type=Path)
    ncaa_src_group.add_argument("--fetch-live-outcomes", action="store_true")
    p_ncaa_bf.add_argument("--output-json", type=Path)
    p_ncaa_bf.add_argument("--max-workers", type=int, default=8)

    p_ncaa_bt = sub.add_parser(
        "backtest-ncaa",
        help="Run strict-PIT pre-game walk-forward NCAA D1 (NCAAM or NCAAW) prediction & outcome backfill.",
    )
    p_ncaa_bt.add_argument("--league", required=True, choices=("NCAAM", "NCAAW"))
    p_ncaa_bt.add_argument("--season-start-date", default="2026-11-02", help="YYYY-MM-DD season start")
    p_ncaa_bt.add_argument("--eval-start-date", required=True, help="YYYY-MM-DD eval window start")
    p_ncaa_bt.add_argument("--end-date", required=True, help="YYYY-MM-DD eval window end inclusive")
    p_ncaa_bt.add_argument("--prior-season-start", help="Optional prior season start YYYY-MM-DD")
    p_ncaa_bt.add_argument("--prior-season-end", help="Optional prior season end YYYY-MM-DD")
    p_ncaa_bt.add_argument("--tipoff-freeze-seconds", type=int, default=180)
    p_ncaa_bt.add_argument("--state-dir", type=Path, help="Optional state-dir to write & settle snapshots.jsonl")
    p_ncaa_bt.add_argument("--output-json", type=Path)
    p_ncaa_bt.add_argument("--max-workers", type=int, default=8)

    args = parser.parse_args(argv)
    spec = NbaBacktestSpec()
    spec.validate()

    if args.command == "settle":
        unresolved_issues = []
        if args.outcomes_json is not None:
            outcomes = load_outcomes_json(args.outcomes_json)
        else:
            games_meta = extract_games_meta_from_state_dir(args.state_dir)
            outcomes, unresolved_issues = resolve_live_outcomes_for_games(games_meta)
        report = settle_shadow_state_dir(
            args.state_dir,
            outcomes=outcomes,
            spec=spec,
            unresolved_issues=unresolved_issues,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-history":
        manifest = fetch_historical_nba_dataset(
            args.start_date,
            args.end_date,
            args.out,
            tipoff_freeze_seconds=args.tipoff_freeze_seconds,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-history":
        report = run_historical_trade_only_backtest(
            args.dataset,
            spec=spec,
            slippage_bps_list=_parse_slippage_bps(args.slippage_bps),
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-inplay":
        manifest = fetch_historical_inplay_dataset(
            args.start_date,
            args.end_date,
            args.out,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-inplay":
        inplay_spec = InPlayModelSpec(
            sigma_full_pts=args.sigma_full_pts,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        report = run_inplay_backtest(
            args.dataset,
            spec=inplay_spec,
            slippage_bps_list=_parse_slippage_bps(args.slippage_bps),
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-inplay-kalshi":
        manifest = fetch_kalshi_inplay_study_dataset(
            args.start_date,
            args.end_date,
            args.out,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-inplay-kalshi":
        inplay_spec = InPlayModelSpec(
            sigma_full_pts=args.sigma_full_pts,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        report = run_kalshi_inplay_falsification_study(
            args.dataset,
            spec=inplay_spec,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-alpha-study":
        manifest = fetch_outer_loop_alpha_dataset(
            args.start_date,
            args.end_date,
            args.out,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
            min_shock_bps=args.min_shock_bps,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-alpha-study":
        report = run_outer_loop_alpha_study(
            args.dataset,
            l2_lambda=args.l2_lambda,
            min_model_edge_bps=args.min_model_edge_bps,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-prediction-dip":
        manifest = fetch_season_prediction_dip_dataset(
            args.season_start_date,
            args.eval_start_date,
            args.end_date,
            args.out,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-prediction-dip":
        report = run_prediction_and_dip_study(
            args.dataset,
            min_train_games=args.min_train_games,
            l2_lambda=args.l2_lambda,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-player-injury":
        manifest = fetch_player_injury_study_dataset(
            args.season_start_date,
            args.eval_start_date,
            args.end_date,
            args.out,
            max_workers=args.max_workers,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-player-injury":
        report = run_player_injury_brier_study(
            args.dataset,
            min_train_games=args.min_train_games,
            l2_lambda=args.l2_lambda,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-q4-ontology":
        manifest = fetch_q4_ontology_dataset(
            args.season_start_date,
            args.eval_start_date,
            args.end_date,
            args.out,
            dead_ball_buffer_secs=args.dead_ball_buffer_secs,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-q4-ontology":
        report = run_q4_ontology_study(
            args.dataset,
            min_train_games=args.min_train_games,
            l2_lambda=args.l2_lambda,
            artifact_out_path=args.artifact_out,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "fetch-cross-season-rapm":
        manifest = fetch_cross_season_rapm_dataset(
            args.prior_season_start,
            args.prior_season_end,
            args.prior_train_start,
            args.cur_season_start,
            args.eval_start_date,
            args.end_date,
            args.out,
            max_workers=args.max_workers,
            pdf_cache_dir=args.pdf_cache_dir,
        )
        print(json.dumps(manifest, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-cross-season-rapm":
        report = run_cross_season_rapm_study(
            args.dataset,
            min_single_season_train=args.min_single_season_train,
            min_cross_season_train=args.min_cross_season_train,
            l2_lambda=args.l2_lambda,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "export-rapm-table":
        artifact = export_cross_season_rapm_player_table(
            args.prior_season_start,
            args.prior_season_end,
            args.cur_season_start,
            args.as_of_date,
            args.out,
            max_workers=args.max_workers,
        )
        print(
            json.dumps(
                {
                    "schema_version": artifact["schema_version"],
                    "as_of_date": artifact["as_of_date"],
                    "player_count": artifact["player_count"],
                    "prior_games_used": artifact["prior_games_used"],
                    "cur_games_used": artifact["cur_games_used"],
                    "artifact_sha256": artifact["artifact_sha256"],
                    "out": str(args.out),
                },
                indent=2,
                sort_keys=True,
            )
        )
        return 0

    if args.command == "long-gamma-replay":
        report = replay_l2_tape_long_gamma(args.tape, clip_shares=args.clip_shares)
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "long-gamma-strangle-scan":
        report = scan_live_nba_strangle_long_gamma(
            args.date,
            clip_shares=args.clip_shares,
            max_workers=args.max_workers,
            empirical_margins_path=args.empirical_margins,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "q4-surge-study":
        report = run_q4_surge_study_file(
            args.dataset,
            profiles_out_path=args.profiles_out,
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "q4-surge-l2-replay":
        report = replay_l2_tape_q4_surge_file(
            args.tape,
            args.profiles,
            outcomes_path=args.outcomes_json,
            spec=Q4L2ReplaySpec(clip_shares=args.clip_shares),
        )
        if args.output_json is not None:
            write_json_canonical(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command in {"predict-ncaa", "backfill-ncaa", "backtest-ncaa"}:
        if args.state_dir is not None:
            args.state_dir = args.state_dir.resolve()
        if args.output_json is not None:
            args.output_json = args.output_json.resolve()

    if args.command == "predict-ncaa":
        if args.date and (args.start_date or args.end_date):
            raise ValueError(
                "predict-ncaa cannot combine --date with --start-date or --end-date"
            )
        if bool(args.start_date) != bool(args.end_date):
            raise ValueError(
                "predict-ncaa requires both --start-date and --end-date when specifying a date range"
            )
        if args.date:
            t_start = t_end = args.date
        elif args.start_date and args.end_date:
            t_start, t_end = args.start_date, args.end_date
        else:
            raise ValueError("predict-ncaa requires either --date or both --start-date and --end-date")
        if bool(args.prior_season_start) != bool(args.prior_season_end):
            raise ValueError(
                "predict-ncaa requires both --prior-season-start and --prior-season-end or neither"
            )
        known_ms: int | None = None
        if args.known_at:
            parsed_known = parse_iso_utc_strict(args.known_at)
            if parsed_known is None:
                raise ValueError(
                    f"Invalid --known-at '{args.known_at}': expected ISO-8601 timestamp with explicit timezone offset"
                )
            known_ms = int(round(parsed_known.timestamp() * 1000))
        prior_range = (
            (args.prior_season_start, args.prior_season_end)
            if (args.prior_season_start and args.prior_season_end)
            else None
        )
        report = run_ncaa_live_schedule_prediction(
            args.league,
            target_start_date=t_start,
            target_end_date=t_end,
            season_start_date=args.season_start_date,
            state_dir=args.state_dir,
            known_at_utc_ms=known_ms,
            prior_season_range=prior_range,
            monday_v3_out=args.monday_v3_out,
            output_json=args.output_json,
            max_workers=args.max_workers,
        )
        if args.output_json is not None:
            _write_ncaa_report_no_clock_mix(args.output_json, report)
        if args.print_table:
            print(format_ncaa_prediction_table(report), file=sys.stderr)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "backfill-ncaa":
        validate_ncaa_output_paths(args.state_dir, output_json=args.output_json)
        loaded_outcomes = (
            load_outcomes_json(args.outcomes_json) if args.outcomes_json is not None else None
        )
        report = backfill_ncaa_outcomes_for_state_dir(
            args.state_dir,
            outcomes=loaded_outcomes,
            fetch_live_outcomes=bool(args.fetch_live_outcomes),
            max_workers=args.max_workers,
        )
        if args.output_json is not None:
            _write_ncaa_report_no_clock_mix(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    if args.command == "backtest-ncaa":
        if args.state_dir is not None:
            validate_ncaa_output_paths(args.state_dir, output_json=args.output_json)
        if bool(args.prior_season_start) != bool(args.prior_season_end):
            raise ValueError(
                "backtest-ncaa requires both --prior-season-start and --prior-season-end or neither"
            )
        prior_range = (
            (args.prior_season_start, args.prior_season_end)
            if (args.prior_season_start and args.prior_season_end)
            else None
        )
        report = run_ncaa_walkforward_backtest_and_backfill(
            args.league,
            season_start_date=args.season_start_date,
            eval_start_date=args.eval_start_date,
            end_date=args.end_date,
            state_dir=args.state_dir,
            tipoff_freeze_seconds=args.tipoff_freeze_seconds,
            prior_season_range=prior_range,
            max_workers=args.max_workers,
        )
        if args.output_json is not None:
            _write_ncaa_report_no_clock_mix(args.output_json, report)
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0

    return 2


if __name__ == "__main__":
    sys.exit(main())
