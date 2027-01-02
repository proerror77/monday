"""Offline-deterministic unit and regression tests for NCAA D1 (`NCAAM` / `NCAAW`) predictions."""

from __future__ import annotations

import json
import os
import tempfile
import unittest
from pathlib import Path
from typing import Any

from python.nba_backtest.cli import main as cli_main
from python.nba_backtest.ncaa import (
    CLOCK_MODE_EXPLICIT_REPLAY,
    CLOCK_MODE_LIVE_WALL,
    CLOCK_MODE_WALKFORWARD_REPLAY,
    NCAAM_SPEC,
    NCAAW_SPEC,
    NCAA_BACKFILL_REPORT_SCHEMA,
    NCAA_MONDAY_V3_PROJECTION_SCHEMA,
    NCAA_PREDICTION_REPORT_SCHEMA,
    NcaaLeagueSpec,
    NcaaScheduleGame,
    NcaaTeamRecord,
    NcaaTeamRegistry,
    NcaaVenueInfo,
    _write_ncaa_research_snapshot,
    backfill_ncaa_outcomes_for_state_dir,
    build_ncaa_monday_v3_projection,
    compute_ncaa_elo_win_prob,
    deduplicate_ncaa_games,
    evaluate_ncaa_pregame_predictions,
    get_ncaa_league_spec,
    make_canonical_ncaa_event_slug,
    make_canonical_ncaa_game_id,
    make_canonical_ncaa_team_id,
    parse_espn_ncaa_scoreboard_event,
    parse_espn_ncaa_teams_payload,
    parse_iso_utc_strict,
    persist_ncaa_prediction_state_dir,
    resolve_ncaa_outcomes_from_schedule_games,
    run_ncaa_live_schedule_prediction,
    run_ncaa_walkforward_backtest_and_backfill,
    update_ncaa_mov_elo,
    utc_ms_to_eastern_slate_date,
    validate_ncaa_output_paths,
    write_ncaa_export,
)
from python.nba_backtest.settlement import (
    GameOutcome,
    _is_valid_pregame_forecast_row,
    compute_forecast_metrics,
    extract_games_meta_from_state_dir,
    load_outcomes_json,
    resolve_live_outcomes_for_games,
    settle_shadow_state_dir,
    verify_and_load_snapshots,
    write_json_canonical,
)
from python.nba_backtest.spec import (
    NbaBacktestSpec,
    canonical_jcs_string,
    sha256_jcs_value,
)


def _build_registry(league: str, team_defs: list[tuple[str, str, str]]) -> NcaaTeamRegistry:
    return NcaaTeamRegistry(
        league,
        [
            NcaaTeamRecord(
                canonical_team_id=make_canonical_ncaa_team_id(league, tid),
                league=league,
                espn_team_id=tid,
                abbreviation=abbr,
                display_name=name,
                short_display_name=name,
                location=name.split()[0],
                is_d1=True,
            )
            for tid, abbr, name in team_defs
        ],
    )


def _make_game(
    league: str,
    ev_id: str,
    date_iso: str,
    tipoff_utc: str | None,
    away_tid: str | None,
    away_abbr: str,
    home_tid: str | None,
    home_abbr: str,
    *,
    status: str = "scheduled",
    neutral_site: bool = False,
    away_is_d1: bool = True,
    home_is_d1: bool = True,
    away_score: int | None = None,
    home_score: int | None = None,
    settled_utc_ms: int | None = None,
) -> NcaaScheduleGame:
    spec = NCAAM_SPEC if league == "NCAAM" else NCAAW_SPEC
    parsed_dt = parse_iso_utc_strict(tipoff_utc) if tipoff_utc else None
    tip_ms = int(round(parsed_dt.timestamp() * 1000)) if parsed_dt is not None else None
    away_cid = make_canonical_ncaa_team_id(league, away_tid) if away_tid else None
    home_cid = make_canonical_ncaa_team_id(league, home_tid) if home_tid else None
    winner_cid = None
    if status == "final" and away_score is not None and home_score is not None:
        winner_cid = away_cid if away_score > home_score else home_cid
    return NcaaScheduleGame(
        canonical_game_id=make_canonical_ncaa_game_id(league, ev_id),
        espn_event_id=ev_id,
        poly_slug=make_canonical_ncaa_event_slug(league, away_abbr, home_abbr, date_iso, ev_id),
        league=spec.league,
        division=spec.division,
        season_year=2027,
        season_type=2,
        slate_date_iso=date_iso,
        date_utc=parsed_dt.date().isoformat() if parsed_dt else None,
        tipoff_utc=tipoff_utc,
        tipoff_utc_ms=tip_ms,
        time_valid=tip_ms is not None,
        status=status,
        raw_espn_status_name=f"STATUS_{status.upper()}",
        raw_espn_status_detail=status,
        neutral_site=neutral_site,
        conference_competition=False,
        venue=NcaaVenueInfo("100", "Test Arena", "Durham", "NC"),
        away_team_id=away_cid,
        home_team_id=home_cid,
        away_espn_team_id=away_tid,
        home_espn_team_id=home_tid,
        away_team_abbr=away_abbr,
        home_team_abbr=home_abbr,
        away_team_name=f"{away_abbr} Team",
        home_team_name=f"{home_abbr} Team",
        away_is_d1=away_is_d1,
        home_is_d1=home_is_d1,
        away_score=away_score,
        home_score=home_score,
        winner_team_id=winner_cid,
        completed_periods=spec.regulation_periods if status == "final" else None,
        settled_utc_ms=settled_utc_ms,
    )


class TestNcaaLeagueSeparationAndIdentifiers(unittest.TestCase):
    def test_mens_and_womens_same_school_never_collide(self) -> None:
        # Duke Men's and Duke Women's both use ESPN school ID 150 and abbreviation DUKE!
        duke_m = make_canonical_ncaa_team_id("NCAAM", "150")
        duke_w = make_canonical_ncaa_team_id("NCAAW", "150")
        self.assertEqual(duke_m, "NCAAM:150")
        self.assertEqual(duke_w, "NCAAW:150")
        self.assertNotEqual(duke_m, duke_w)

        gid_m = make_canonical_ncaa_game_id("NCAAM", "401909692")
        gid_w = make_canonical_ncaa_game_id("NCAAW", "401909692")
        self.assertEqual(gid_m, "ncaam:espn:401909692")
        self.assertEqual(gid_w, "ncaaw:espn:401909692")
        self.assertNotEqual(gid_m, gid_w)

        # League specs have distinct basketball format and modeling parameters (not copied NBA defaults)
        self.assertEqual(NCAAM_SPEC.regulation_periods, 2)
        self.assertEqual(NCAAM_SPEC.period_minutes, 20)
        self.assertEqual(NCAAW_SPEC.regulation_periods, 4)
        self.assertEqual(NCAAW_SPEC.period_minutes, 10)
        self.assertNotEqual(NCAAM_SPEC.elo_home_adv, NCAAW_SPEC.elo_home_adv)
        self.assertNotEqual(NCAAM_SPEC.elo_scale, NCAAW_SPEC.elo_scale)
        self.assertNotEqual(NCAAM_SPEC.mov_cap_pts, NCAAW_SPEC.mov_cap_pts)
        self.assertNotEqual(NCAAM_SPEC.model_id, NCAAW_SPEC.model_id)

        reg_m = _build_registry("NCAAM", [("150", "DUKE", "Duke Blue Devils"), ("238", "VAN", "Vanderbilt")])
        reg_w = _build_registry("NCAAW", [("150", "DUKE", "Duke Blue Devils"), ("238", "VAN", "Vanderbilt")])
        self.assertTrue(reg_m.is_verified_d1_team("NCAAM:150"))
        self.assertTrue(reg_w.is_verified_d1_team("NCAAW:150"))
        with self.assertRaises(ValueError):
            reg_m.is_verified_d1_team("NCAAW:150")
        with self.assertRaises(ValueError):
            reg_w.get("NCAAM:150")

    def test_cross_league_game_or_state_dir_injection_fails_closed(self) -> None:
        m_hist = [
            _make_game(
                "NCAAM", f"10{i}", f"2026-11-{10+i:02d}", f"2026-11-{10+i:02d}T00:00:00Z",
                "150", "DUKE", "238", "VAN", status="final", away_score=80, home_score=70,
            )
            for i in range(4)
        ]
        w_target = _make_game(
            "NCAAW", "200", "2026-12-01", "2026-12-01T00:00:00Z",
            "150", "DUKE", "238", "VAN", status="scheduled",
        )
        with self.assertRaises(ValueError):
            evaluate_ncaa_pregame_predictions(
                "NCAAM",
                season_games=m_hist,
                target_games=[w_target],
                known_at_utc_ms=1_796_000_000_000,
            )

        m_target = _make_game(
            "NCAAM", "201", "2026-12-01", "2026-12-01T23:00:00Z",
            "150", "DUKE", "238", "VAN", status="scheduled",
        )
        m_batch = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=m_hist,
            target_games=[m_target],
            known_at_utc_ms=1_796_080_000_000,
        )
        self.assertEqual(m_batch["predicted_game_count"], 1)

        w_hist = [
            _make_game(
                "NCAAW", f"30{i}", f"2026-11-{10+i:02d}", f"2026-11-{10+i:02d}T00:00:00Z",
                "150", "DUKE", "238", "VAN", status="final", away_score=60, home_score=85,
            )
            for i in range(4)
        ]
        w_batch = evaluate_ncaa_pregame_predictions(
            "NCAAW",
            season_games=w_hist,
            target_games=[
                _make_game(
                    "NCAAW", "399", "2026-12-01", "2026-12-01T23:00:00Z",
                    "150", "DUKE", "238", "VAN", status="scheduled",
                )
            ],
            known_at_utc_ms=1_796_080_000_000,
        )
        # Duke Men's won all 4 games (>50%), while Duke Women's lost all 4 games (<50%): zero collision!
        self.assertGreater(m_batch["predictions"][0]["predicted_away_win_prob"], 0.60)
        self.assertLess(w_batch["predictions"][0]["predicted_away_win_prob"], 0.40)

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td)
            persist_ncaa_prediction_state_dir(
                sdir, m_batch, captured_utc_ms=1_796_080_000_000, date_iso="2026-12-01"
            )
            with self.assertRaises(ValueError):
                persist_ncaa_prediction_state_dir(
                    sdir, w_batch, captured_utc_ms=1_796_080_001_000, date_iso="2026-12-01"
                )


class TestNeutralSiteAndWalkForwardSymmetry(unittest.TestCase):
    def test_neutral_site_zeros_home_advantage_in_both_elo_and_calibrated_l2(self) -> None:
        # Equal ratings at neutral site -> exact 0.50; campus home court -> away < 0.50
        p_neutral = compute_ncaa_elo_win_prob(1550.0, 1550.0, neutral_site=True, spec=NCAAM_SPEC)
        p_campus = compute_ncaa_elo_win_prob(1550.0, 1550.0, neutral_site=False, spec=NCAAM_SPEC)
        self.assertAlmostEqual(p_neutral, 0.50, places=9)
        self.assertLess(p_campus, 0.40)

        # Elo update symmetry on neutral court: A beating B 75-70 away == A beating B 75-70 home
        a1, b1 = update_ncaa_mov_elo(
            1500.0, 1500.0, away_score=75, home_score=70, neutral_site=True,
            away_prior_games=5, home_prior_games=5, spec=NCAAM_SPEC,
        )
        b2, a2 = update_ncaa_mov_elo(
            1500.0, 1500.0, away_score=70, home_score=75, neutral_site=True,
            away_prior_games=5, home_prior_games=5, spec=NCAAM_SPEC,
        )
        self.assertAlmostEqual(a1, a2, places=9)
        self.assertAlmostEqual(b1, b2, places=9)

        # Train walk-forward L2 calibrator on campus-heavy games (min_calibration_train_games=12)
        small_cal_spec = NcaaLeagueSpec(
            **{**NCAAM_SPEC.to_dict(), "min_calibration_train_games": 12}
        )
        hist: list[NcaaScheduleGame] = []
        # Create 6 teams playing 24 campus games where home team wins ~75%
        tids = [("10", "T10"), ("20", "T20"), ("30", "T30"), ("40", "T40"), ("50", "T50"), ("60", "T60")]
        ev_counter = 1000
        for day in range(1, 13):
            date_iso = f"2026-11-{day:02d}"
            tip = f"{date_iso}T00:00:00Z"
            for pair_idx in range(3):
                a_id, a_ab = tids[(pair_idx * 2 + day) % 6]
                h_id, h_ab = tids[(pair_idx * 2 + day + 1) % 6]
                ev_counter += 1
                home_wins = (ev_counter % 4 != 0)
                hist.append(
                    _make_game(
                        "NCAAM",
                        str(ev_counter),
                        date_iso,
                        tip,
                        a_id,
                        a_ab,
                        h_id,
                        h_ab,
                        status="final",
                        neutral_site=False,
                        away_score=68 if home_wins else 79,
                        home_score=77 if home_wins else 71,
                    )
                )

        # Evaluate T10 vs T40 at NEUTRAL SITE in both away/home orientations under calibrated L2!
        g_ab_neutral = _make_game(
            "NCAAM", "9001", "2026-12-05", "2026-12-05T20:00:00Z",
            "10", "T10", "40", "T40", status="scheduled", neutral_site=True,
        )
        g_ba_neutral = _make_game(
            "NCAAM", "9002", "2026-12-05", "2026-12-05T20:00:00Z",
            "40", "T40", "10", "T10", status="scheduled", neutral_site=True,
        )
        g_ab_campus = _make_game(
            "NCAAM", "9003", "2026-12-05", "2026-12-05T20:00:00Z",
            "10", "T10", "40", "T40", status="scheduled", neutral_site=False,
        )
        known_ms = int(parse_iso_utc_strict("2026-12-05T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        res = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=hist,
            target_games=[g_ab_neutral, g_ba_neutral, g_ab_campus],
            known_at_utc_ms=known_ms,
            spec=small_cal_spec,
        )
        by_id = {p["espn_event_id"]: p for p in res["predictions"]}
        self.assertEqual(by_id["9001"]["calibration_mode"], "walkforward_l2_logistic")
        # Exact neutral-site antisymmetry: P(T10 beats T40 | neutral) == 1 - P(T40 beats T10 | neutral)
        self.assertAlmostEqual(
            by_id["9001"]["predicted_away_win_prob"],
            by_id["9002"]["predicted_home_win_prob"],
            places=6,
        )
        self.assertEqual(by_id["9001"]["features"]["effective_home_adv_elo"], 0.0)
        # Campus home court gives T40 strictly higher win probability than neutral site
        self.assertGreater(
            by_id["9003"]["predicted_home_win_prob"],
            by_id["9001"]["predicted_home_win_prob"],
        )


class TestTimezoneStatusDeduplicationAndAntiLeakage(unittest.TestCase):
    def test_timezone_normalization_and_naive_rejection(self) -> None:
        # 8:00 PM EST on Dec 21 == 01:00 UTC on Dec 22, slate_date_et == 2026-12-21
        dt_utc = parse_iso_utc_strict("2026-12-21T20:00:00-05:00")
        assert dt_utc is not None
        self.assertEqual(dt_utc.strftime("%Y-%m-%dT%H:%M:%SZ"), "2026-12-22T01:00:00Z")
        # Short hour offset also normalizes cleanly
        dt_short = parse_iso_utc_strict("2026-12-21T17:00-08")
        assert dt_short is not None
        self.assertEqual(dt_short.strftime("%Y-%m-%dT%H:%M:%SZ"), "2026-12-22T01:00:00Z")
        # Naive timestamp without timezone offset MUST fail closed
        self.assertIsNone(parse_iso_utc_strict("2026-12-21T20:00:00"))

    def test_espn_postponed_cancelled_forfeited_tbd_and_rescheduled_dedup(self) -> None:
        reg = parse_espn_ncaa_teams_payload(
            "NCAAM",
            {
                "sports": [
                    {
                        "leagues": [
                            {
                                "teams": [
                                    {"team": {"id": "150", "abbreviation": "DUKE", "displayName": "Duke Blue Devils"}},
                                    {"team": {"id": "2641", "abbreviation": "TTU", "displayName": "Texas Tech Red Raiders"}},
                                ]
                            }
                        ]
                    }
                ]
            },
        )

        def _raw_ev(
            eid: str,
            date_str: str,
            st_name: str,
            st_state: str,
            completed: bool,
            detail: str = "",
            time_valid: bool = True,
            away_id: str = "150",
            away_sc: str = "0",
            home_sc: str = "0",
        ) -> dict[str, Any]:
            return {
                "id": eid,
                "date": date_str,
                "season": {"year": 2027, "type": 2},
                "competitions": [
                    {
                        "date": date_str,
                        "timeValid": time_valid,
                        "neutralSite": False,
                        "status": {
                            "period": 0,
                            "type": {
                                "name": st_name,
                                "state": st_state,
                                "completed": completed,
                                "detail": detail,
                                "shortDetail": detail,
                            },
                        },
                        "competitors": [
                            {"homeAway": "away", "score": away_sc, "team": {"id": away_id, "abbreviation": "DUKE"}},
                            {"homeAway": "home", "score": home_sc, "team": {"id": "2641", "abbreviation": "TTU"}},
                        ],
                    }
                ],
            }

        # Real ESPN trap: STATUS_POSTPONED and STATUS_CANCELED report `state="post", completed=False`!
        ev_postponed = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("501", "2026-11-14T16:00Z", "STATUS_POSTPONED", "post", False, "Postponed"),
            reg,
        )
        ev_cancelled = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("502", "2026-11-15T22:00Z", "STATUS_CANCELED", "post", False, "Canceled"),
            reg,
        )
        ev_forfeit = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("503", "2026-11-16T22:00Z", "STATUS_FINAL", "post", True, "Final (Forfeit)", away_sc="2", home_sc="0"),
            reg,
        )
        ev_tbd_time = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("504", "2026-12-28T05:00Z", "STATUS_SCHEDULED", "pre", False, "TBD", time_valid=False),
            reg,
        )
        ev_tbd_team = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("505", "2026-12-28T20:00Z", "STATUS_SCHEDULED", "pre", False, "Scheduled", away_id="-1"),
            reg,
        )
        # Rescheduled duplicate: event 501 reappears on 2026-12-29 as STATUS_SCHEDULED
        ev_rescheduled_active = parse_espn_ncaa_scoreboard_event(
            "NCAAM",
            _raw_ev("501", "2026-12-29T23:00Z", "STATUS_SCHEDULED", "pre", False, "Scheduled"),
            reg,
        )

        assert ev_postponed and ev_cancelled and ev_forfeit and ev_tbd_time and ev_tbd_team and ev_rescheduled_active
        self.assertEqual(ev_postponed.status, "postponed")
        self.assertEqual(ev_cancelled.status, "cancelled")
        self.assertEqual(ev_forfeit.status, "forfeited")
        self.assertIsNone(ev_forfeit.winner_team_id)
        self.assertEqual(ev_tbd_time.status, "tbd_unscheduled")
        self.assertEqual(ev_tbd_team.status, "tbd_unscheduled")

        deduped = deduplicate_ncaa_games([ev_postponed, ev_rescheduled_active, ev_postponed])
        self.assertEqual(len(deduped), 1)
        self.assertEqual(deduped[0].status, "scheduled")
        self.assertEqual(deduped[0].slate_date_iso, "2026-12-29")
        self.assertEqual(deduped[0].rescheduled_from_dates, ("2026-11-14",))

    def test_strict_known_at_anti_leakage_and_missing_data_skips(self) -> None:
        # 3 completed D1 games for DUKE (150) and TTU (2641), only 1 for UNC (153), and a non-D1 game
        prior_games = [
            _make_game(
                "NCAAM", f"100{i}", f"2026-11-{10+i:02d}", f"2026-11-{10+i:02d}T00:00:00Z",
                "150", "DUKE", "2641", "TTU", status="final", away_score=82, home_score=74,
            )
            for i in range(3)
        ] + [
            # Non-D1 blowout (120-45) MUST NOT inflate UNC's D1 game count or Elo!
            _make_game(
                "NCAAM", "1099", "2026-11-15", "2026-11-15T00:00:00Z",
                "99999", "D3SCH", "153", "UNC", status="final",
                away_is_d1=False, home_is_d1=True, away_score=45, home_score=120,
            ),
            _make_game(
                "NCAAM", "1100", "2026-11-18", "2026-11-18T00:00:00Z",
                "153", "UNC", "150", "DUKE", status="final", away_score=70, home_score=75,
            ),
        ]

        # Overlapping same-evening game at 00:00Z (not settled at 01:57Z because 00:00Z + 4h = 04:00Z > 01:57Z!)
        overlapping_a = _make_game(
            "NCAAM", "2000", "2026-12-19", "2026-12-20T00:00:00Z",
            "150", "DUKE", "2641", "TTU", status="final", away_score=110, home_score=50,
        )
        overlapping_b = _make_game(
            "NCAAM", "2000", "2026-12-19", "2026-12-20T00:00:00Z",
            "150", "DUKE", "2641", "TTU", status="final", away_score=50, home_score=110,
        )
        future_game = _make_game(
            "NCAAM", "2099", "2026-12-23", "2026-12-23T00:00:00Z",
            "150", "DUKE", "2641", "TTU", status="final", away_score=40, home_score=100,
        )

        target_valid = _make_game(
            "NCAAM", "3001", "2026-12-19", "2026-12-20T02:00:00Z",
            "150", "DUKE", "2641", "TTU", status="scheduled",
        )
        target_insufficient_hist = _make_game(
            "NCAAM", "3002", "2026-12-19", "2026-12-20T02:00:00Z",
            "153", "UNC", "150", "DUKE", status="scheduled",
        )
        target_non_d1 = _make_game(
            "NCAAM", "3003", "2026-12-19", "2026-12-20T02:00:00Z",
            "99999", "D3SCH", "150", "DUKE", status="scheduled", away_is_d1=False,
        )
        target_past_tipoff = _make_game(
            "NCAAM", "3004", "2026-12-19", "2026-12-20T01:30:00Z",
            "150", "DUKE", "2641", "TTU", status="scheduled",
        )
        target_postponed = _make_game(
            "NCAAM", "3005", "2026-12-19", "2026-12-20T03:00:00Z",
            "150", "DUKE", "2641", "TTU", status="postponed",
        )

        known_ms = int(parse_iso_utc_strict("2026-12-20T01:57:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        targets = [
            target_valid,
            target_insufficient_hist,
            target_non_d1,
            target_past_tipoff,
            target_postponed,
        ]

        rep_a = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=prior_games + [overlapping_a, future_game],
            target_games=targets,
            known_at_utc_ms=known_ms,
        )
        rep_b = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=prior_games + [overlapping_b],
            target_games=targets,
            known_at_utc_ms=known_ms,
        )

        # Zero leakage: flipping overlapping 00:00Z game score and removing Dec 23 future game
        # changes ZERO bytes of the 01:57Z prediction!
        self.assertEqual(rep_a["predictions"], rep_b["predictions"])
        self.assertEqual(rep_a["predicted_game_count"], 1)
        self.assertEqual(rep_a["skipped_game_count"], 4)
        self.assertEqual(
            rep_a["skip_reason_counts"],
            {
                "game_status_postponed": 1,
                "insufficient_team_history": 1,
                "known_at_not_before_tipoff": 1,
                "non_d1_opponent": 1,
            },
        )


class TestPersistenceBackfillSettlementAndMondayV3Projection(unittest.TestCase):
    def test_idempotent_snapshots_settle_cli_and_monday_v3_projection(self) -> None:
        prior = [
            _make_game(
                "NCAAW", f"70{i}", f"2026-11-{10+i:02d}", f"2026-11-{10+i:02d}T00:00:00Z",
                "2579", "SC", "87", "ND", status="final", away_score=88, home_score=72,
            )
            for i in range(4)
        ]
        target1 = _make_game(
            "NCAAW", "8001", "2026-12-20", "2026-12-20T21:00:00Z",
            "87", "ND", "2579", "SC", status="scheduled", neutral_site=True,
        )
        target2_postponed_later = _make_game(
            "NCAAW", "8002", "2026-12-20", "2026-12-20T23:00:00Z",
            "2579", "SC", "87", "ND", status="scheduled", neutral_site=False,
        )
        known_ms = int(parse_iso_utc_strict("2026-12-20T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        batch = evaluate_ncaa_pregame_predictions(
            "NCAAW",
            season_games=prior,
            target_games=[target1, target2_postponed_later],
            known_at_utc_ms=known_ms,
        )
        self.assertEqual(batch["schema_version"], NCAA_PREDICTION_REPORT_SCHEMA)
        self.assertEqual(batch["predicted_game_count"], 2)

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "ncaaw-state"
            r1 = persist_ncaa_prediction_state_dir(
                sdir, batch, captured_utc_ms=known_ms, date_iso="2026-12-20"
            )
            r2 = persist_ncaa_prediction_state_dir(
                sdir, batch, captured_utc_ms=known_ms + 60_000, date_iso="2026-12-20"
            )
            self.assertFalse(r1["idempotent_reused"])
            self.assertTrue(r2["idempotent_reused"])
            self.assertEqual(r2["frame_count"], 1)

            frames = verify_and_load_snapshots(sdir / "snapshots.jsonl")
            self.assertEqual(len(frames), 1)

            # Even a full slate produces local tables without a live stream envelope.
            proj = build_ncaa_monday_v3_projection(frames[0], now_utc_ms=known_ms)
            self.assertEqual(proj["schema_version"], "monday.ncaa_research_etl_snapshot.v1")
            self.assertIs(proj["ontology_write_blocked"], True)
            self.assertNotIn("ordered_batches", proj)
            self.assertEqual(proj["schema_version"], NCAA_MONDAY_V3_PROJECTION_SCHEMA)
            self.assertFalse(proj["executable"])
            self.assertNotIn("submit_stream_batch", json.dumps(proj))
            for table in ("Market", "MarketRegime", "Opportunity"):
                self.assertEqual(proj["row_counts"][table], 4)
                self.assertEqual(len(proj["research_tables"][table]), 4)
            self.assertEqual(proj["projection_sha256"], sha256_jcs_value(
                {k: v for k, v in proj.items() if k != "projection_sha256"}
            ))
            for change in (
                {"ontology_write_blocked": False},
                {"ordered_batches": []},
                {"submit_stream_batch": {}},
                {"source": "MarketSource", "rows": []},
                {"schema_version": "legacy"},
            ):
                with self.assertRaisesRegex(ValueError, "Ontology writes blocked"):
                    _write_ncaa_research_snapshot(sdir / "unsafe.json", {**proj, **change})
                self.assertFalse((sdir / "unsafe.json").exists())
            opps = proj["research_tables"]["Opportunity"]
            self.assertEqual(len(opps), 4)
            self.assertTrue(all(o["properties"]["executable"] is False for o in opps))
            self.assertTrue(all(o["key"].startswith("src:opp:ncaaw:") for o in opps))

            # Mock ESPN outcome fetch: 8001 finishes SC 114 - ND 81; 8002 gets postponed after prediction!
            def fake_espn_fetch(url: str) -> dict[str, Any]:
                if "/teams?" in url:
                    return {
                        "sports": [
                            {
                                "leagues": [
                                    {
                                        "teams": [
                                            {"team": {"id": "2579", "abbreviation": "SC", "displayName": "South Carolina Gamecocks"}},
                                            {"team": {"id": "87", "abbreviation": "ND", "displayName": "Notre Dame Fighting Irish"}},
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                return {
                    "events": [
                        {
                            "id": "8001",
                            "date": "2026-12-20T21:00Z",
                            "season": {"year": 2027, "type": 2},
                            "competitions": [
                                {
                                    "date": "2026-12-20T21:00Z",
                                    "timeValid": True,
                                    "neutralSite": True,
                                    "status": {
                                        "period": 4,
                                        "type": {"name": "STATUS_FINAL", "state": "post", "completed": True, "detail": "Final"},
                                    },
                                    "competitors": [
                                        {"homeAway": "away", "score": "81", "team": {"id": "87", "abbreviation": "ND"}},
                                        {"homeAway": "home", "score": "114", "team": {"id": "2579", "abbreviation": "SC"}},
                                    ],
                                }
                            ],
                        },
                        {
                            "id": "8002",
                            "date": "2026-12-20T23:00Z",
                            "season": {"year": 2027, "type": 2},
                            "competitions": [
                                {
                                    "date": "2026-12-20T23:00Z",
                                    "timeValid": True,
                                    "neutralSite": False,
                                    "status": {
                                        "period": 0,
                                        "type": {"name": "STATUS_POSTPONED", "state": "post", "completed": False, "detail": "Postponed"},
                                    },
                                    "competitors": [
                                        {"homeAway": "away", "score": "0", "team": {"id": "2579", "abbreviation": "SC"}},
                                        {"homeAway": "home", "score": "0", "team": {"id": "87", "abbreviation": "ND"}},
                                    ],
                                }
                            ],
                        },
                    ]
                }

            # 1) Existing Monday `settlement.py` pipeline resolves NCAA outcomes seamlessly!
            games_meta = extract_games_meta_from_state_dir(sdir)
            outcomes, issues = resolve_live_outcomes_for_games(games_meta, fetch_fn=fake_espn_fetch)
            self.assertEqual(len(outcomes), 1)
            self.assertEqual(len(issues), 1)
            self.assertEqual(issues[0]["reason"], "game_postponed")

            settled = settle_shadow_state_dir(sdir, outcomes=outcomes, unresolved_issues=issues)
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertLess(settled["forecast_metrics"]["models"]["fair_prob_l2"]["brier"], 0.15)

            # 2) `backfill_ncaa_outcomes_for_state_dir` & CLI `backfill-ncaa --outcomes-json` work offline!
            bf = backfill_ncaa_outcomes_for_state_dir(
                sdir, fetch_live_outcomes=True, fetch_fn=fake_espn_fetch
            )
            self.assertEqual(bf["schema_version"], NCAA_BACKFILL_REPORT_SCHEMA)
            self.assertEqual(bf["reconciled_final_games"], 1)
            self.assertEqual(bf["unresolved_or_nonfinal_games"], 1)
            self.assertEqual(bf["ncaa_calibration"]["calibrated_model"]["accuracy"], 1.0)
            self.assertEqual(
                bf["ncaa_calibration"]["by_venue_type"]["neutral_site"]["n"], 1
            )

            outcomes_json = Path(td) / "outcomes.json"
            outcomes_json.write_text(
                json.dumps([o.to_dict() for o in outcomes.values()]), encoding="utf-8"
            )
            cli_out = Path(td) / "cli-backfill.json"
            rc = cli_main(
                [
                    "backfill-ncaa",
                    "--state-dir",
                    str(sdir),
                    "--outcomes-json",
                    str(outcomes_json),
                    "--output-json",
                    str(cli_out),
                ]
            )
            self.assertEqual(rc, 0)
            cli_rep = json.loads(cli_out.read_text(encoding="utf-8"))
            self.assertEqual(cli_rep["reconciled_final_games"], 1)

    def test_extreme_ncaa_mismatch_probabilities_are_scored_without_dropping_rows(self) -> None:
        from python.nba_backtest.ncaa import compute_ncaa_calibration_summary
        from python.nba_backtest.settlement import GameOutcome, compute_forecast_metrics

        latest = {
            "ncaaw-alcn-lsu-2026-12-27-401912976": {
                "game_id": "ncaaw:espn:401912976",
                "espn_event_id": "401912976",
                "league": "NCAAW",
                "date_iso": "2026-12-27",
                "tipoff_utc": "2026-12-27T20:00:00Z",
                "tipoff_utc_ms": 1_798_315_200_000,
                "known_at_utc": "2026-12-27T19:57:00Z",
                "known_at_utc_ms": 1_798_315_020_000,
                "neutral_site": False,
                "away_team": "NCAAW:2016",
                "home_team": "NCAAW:99",
                "away_report": {"fair_prob_l2": 0.004, "zero_fit_elo_prob": 0.015},
            }
        }
        outcomes = {
            "ncaaw-alcn-lsu-2026-12-27-401912976": GameOutcome(
                poly_slug="ncaaw-alcn-lsu-2026-12-27-401912976",
                date_iso="2026-12-27",
                away_team="NCAAW:2016",
                home_team="NCAAW:99",
                winner_team="NCAAW:99",
                away_score=44,
                home_score=96,
                status="final",
                authoritative_tipoff_utc_ms=1_798_315_200_000,
                game_id="ncaaw:espn:401912976",
            )
        }
        cal = compute_ncaa_calibration_summary(latest, outcomes)
        self.assertEqual(cal["calibrated_model"]["n"], 1)
        self.assertEqual(cal["zero_fit_elo_control"]["n"], 1)
        fm = compute_forecast_metrics(latest, outcomes)
        self.assertEqual(fm["models"]["fair_prob_l2"]["n"], 1)
        self.assertEqual(fm["models"]["zero_fit_elo_prob"]["n"], 1)


class TestRound1AdversarialRemediations(unittest.TestCase):
    def test_post_midnight_et_broadcast_day_rollover_and_padded_outcome_resolution(self) -> None:
        # P1-1: Real Maui/Players Era late tipoff at 2026-11-25T05:49:00Z (00:49 AM EST on Nov 25,
        # 9:49 PM PST on Nov 24) lives on ESPN's `?dates=20261124` scoreboard and NOT `?dates=20261125`.
        tip_dt = parse_iso_utc_strict("2026-11-25T05:49:00Z")
        assert tip_dt is not None
        tip_ms = int(round(tip_dt.timestamp() * 1000))
        self.assertEqual(utc_ms_to_eastern_slate_date(tip_ms), "2026-11-24")

        teams_payload = {
            "sports": [
                {
                    "leagues": [
                        {
                            "teams": [
                                {"team": {"id": "2250", "abbreviation": "GONZ", "displayName": "Gonzaga Bulldogs"}},
                                {"team": {"id": "2306", "abbreviation": "KSU", "displayName": "Kansas State Wildcats"}},
                            ]
                        }
                    ]
                }
            ]
        }

        def _mk_sb_ev(
            eid: str,
            iso_utc: str,
            *,
            final: bool,
            away_sc: int = 88,
            home_sc: int = 77,
            neutral: bool = True,
        ) -> dict[str, Any]:
            return {
                "id": eid,
                "date": iso_utc,
                "season": {"year": 2027, "type": 2},
                "competitions": [
                    {
                        "date": iso_utc,
                        "timeValid": True,
                        "neutralSite": neutral,
                        "status": {
                            "period": 2 if final else 0,
                            "type": {
                                "name": "STATUS_FINAL" if final else "STATUS_SCHEDULED",
                                "state": "post" if final else "pre",
                                "completed": final,
                                "detail": "Final" if final else "Scheduled",
                            },
                        },
                        "competitors": [
                            {"homeAway": "away", "score": str(away_sc if final else 0), "team": {"id": "2250", "abbreviation": "GONZ"}},
                            {"homeAway": "home", "score": str(home_sc if final else 0), "team": {"id": "2306", "abbreviation": "KSU"}},
                        ],
                    }
                ],
            }

        prior_by_date = {
            "20261110": [_mk_sb_ev("401900001", "2026-11-10T23:00:00Z", final=True, away_sc=85, home_sc=72)],
            "20261114": [_mk_sb_ev("401900002", "2026-11-14T23:00:00Z", final=True, away_sc=79, home_sc=74)],
            "20261118": [_mk_sb_ev("401900003", "2026-11-18T23:00:00Z", final=True, away_sc=81, home_sc=76)],
        }

        def make_espn_router(*, target_final: bool) -> Any:
            def _fetch(url: str) -> dict[str, Any]:
                if "/teams?" in url:
                    return teams_payload
                # Late 05:49Z game is ONLY served on `?dates=20261124` (absent on `?dates=20261125`!)
                if "dates=20261124" in url:
                    return {
                        "events": [
                            _mk_sb_ev(
                                "401909800",
                                "2026-11-25T05:49:00Z",
                                final=target_final,
                                away_sc=90,
                                home_sc=78,
                                neutral=True,
                            )
                        ]
                    }
                for d_compact, evs in prior_by_date.items():
                    if f"dates={d_compact}" in url:
                        return {"events": evs}
                return {"events": []}

            return _fetch

        with tempfile.TemporaryDirectory() as td:
            pred_dir = Path(td) / "live-nov24"
            known_dt = parse_iso_utc_strict("2026-11-24T18:00:00Z")
            assert known_dt is not None
            known_ms = int(round(known_dt.timestamp() * 1000))

            # 1) `predict-ncaa` for 2026-11-24 retains the 00:49 AM EST (05:49Z) game on slate 2026-11-24
            live_rep = run_ncaa_live_schedule_prediction(
                "NCAAM",
                target_start_date="2026-11-24",
                target_end_date="2026-11-24",
                season_start_date="2026-11-08",
                state_dir=pred_dir,
                known_at_utc_ms=known_ms,
                fetch_fn=make_espn_router(target_final=False),
            )
            self.assertEqual(live_rep["predicted_game_count"], 1)
            pred0 = live_rep["predictions"][0]
            self.assertEqual(pred0["game_id"], "ncaam:espn:401909800")
            self.assertEqual(pred0["date_iso"], "2026-11-24")
            self.assertEqual(pred0["date_utc"], "2026-11-25")

            # 2) `settle` live outcome resolution resolves via ±1d padding with 0 `game_not_found_on_espn`
            # even if a caller only supplies `date_utc=2026-11-25`!
            games_meta = extract_games_meta_from_state_dir(pred_dir)
            utc_only_meta = [{**games_meta[0], "date_iso": "2026-11-25"}]
            outcomes_utc_only, issues_utc_only = resolve_live_outcomes_for_games(
                utc_only_meta, fetch_fn=make_espn_router(target_final=True)
            )
            self.assertEqual(issues_utc_only, [])
            self.assertEqual(len(outcomes_utc_only), 1)

            outcomes, issues = resolve_live_outcomes_for_games(
                games_meta, fetch_fn=make_espn_router(target_final=True)
            )
            self.assertEqual(issues, [])
            settled = settle_shadow_state_dir(pred_dir, outcomes=outcomes, unresolved_issues=issues)
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)

            # 3) `backfill-ncaa` resolves via ±1d padding with 0 `game_not_found_on_espn`
            bf_rep = backfill_ncaa_outcomes_for_state_dir(
                pred_dir,
                fetch_live_outcomes=True,
                fetch_fn=make_espn_router(target_final=True),
            )
            self.assertEqual(bf_rep["predicted_pregame_games"], 1)
            self.assertEqual(bf_rep["reconciled_final_games"], 1)
            self.assertEqual(bf_rep["unresolved_outcome_issues"], [])

            # 4) `backtest-ncaa` ending on `end_date=2026-11-24` includes & reconciles the 05:49Z game
            bt_dir = Path(td) / "bt-nov24"
            bt_rep = run_ncaa_walkforward_backtest_and_backfill(
                "NCAAM",
                season_start_date="2026-11-08",
                eval_start_date="2026-11-24",
                end_date="2026-11-24",
                state_dir=bt_dir,
                fetch_fn=make_espn_router(target_final=True),
            )
            self.assertEqual(bt_rep["predicted_game_count"], 1)
            self.assertEqual(bt_rep["total_games"], 1)
            self.assertEqual(bt_rep["unresolved_outcome_issues"], [])

    def test_multiframe_rescheduled_game_deduplicated_by_canonical_game_id(self) -> None:
        # P1-2: Same `espn_event_id` ("501") predicted in Frame 1 on Dec 10, then postponed and
        # predicted again in Frame 2 on Dec 12 under a new `poly_slug` MUST score ONCE (latest frame).
        hist = [
            _make_game(
                "NCAAM", f"10{i}", f"2026-11-{10+i:02d}", f"2026-11-{10+i:02d}T23:00:00Z",
                "150", "DUKE", "238", "VAN", status="final", away_score=82, home_score=71,
            )
            for i in range(4)
        ]
        g_dec10 = _make_game(
            "NCAAM", "501", "2026-12-10", "2026-12-10T23:00:00Z",
            "150", "DUKE", "238", "VAN", status="scheduled", neutral_site=False,
        )
        # Before Dec 12 reschedule, add one extra game on Dec 11 so Frame 2's probability differs
        extra_dec11 = _make_game(
            "NCAAM", "199", "2026-12-11", "2026-12-11T18:00:00Z",
            "150", "DUKE", "238", "VAN", status="final", away_score=65, home_score=88,
        )
        g_dec12_rescheduled = _make_game(
            "NCAAM", "501", "2026-12-12", "2026-12-12T23:00:00Z",
            "150", "DUKE", "238", "VAN", status="scheduled", neutral_site=True,
        )
        g_dec12_final = _make_game(
            "NCAAM", "501", "2026-12-12", "2026-12-12T23:00:00Z",
            "150", "DUKE", "238", "VAN", status="final", neutral_site=True,
            away_score=79, home_score=73,
        )

        known_f1 = int(parse_iso_utc_strict("2026-12-10T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        known_f2 = int(parse_iso_utc_strict("2026-12-12T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        batch_f1 = evaluate_ncaa_pregame_predictions(
            "NCAAM", season_games=hist, target_games=[g_dec10], known_at_utc_ms=known_f1
        )
        batch_f2 = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=hist + [extra_dec11],
            target_games=[g_dec12_rescheduled],
            known_at_utc_ms=known_f2,
        )
        self.assertNotEqual(
            batch_f1["predictions"][0]["poly_slug"],
            batch_f2["predictions"][0]["poly_slug"],
        )
        self.assertEqual(
            batch_f1["predictions"][0]["game_id"],
            batch_f2["predictions"][0]["game_id"],
        )

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "resched-state"
            persist_ncaa_prediction_state_dir(
                sdir, batch_f1, captured_utc_ms=known_f1, date_iso="2026-12-10"
            )
            persist_ncaa_prediction_state_dir(
                sdir, batch_f2, captured_utc_ms=known_f2, date_iso="2026-12-12"
            )
            frames = verify_and_load_snapshots(sdir / "snapshots.jsonl")
            self.assertEqual(len(frames), 2)

            # `extract_games_meta_from_state_dir` retains only the latest frame's poly_slug for game 501
            meta = extract_games_meta_from_state_dir(sdir)
            self.assertEqual(len(meta), 1)
            self.assertEqual(meta[0]["poly_slug"], "ncaam-duke-van-2026-12-12-501")
            self.assertEqual(meta[0]["date_iso"], "2026-12-12")

            # Direct `resolve_ncaa_outcomes_from_schedule_games` also deduplicates raw multi-frame rows
            raw_two_rows = [batch_f1["predictions"][0], batch_f2["predictions"][0]]
            direct_out, direct_issues = resolve_ncaa_outcomes_from_schedule_games(
                raw_two_rows, [g_dec12_final], spec=NCAAM_SPEC
            )
            self.assertEqual(direct_issues, [])
            self.assertEqual(list(direct_out.keys()), ["ncaam-duke-van-2026-12-12-501"])

            def fake_espn_dec12(url: str) -> dict[str, Any]:
                if "/teams?" in url:
                    return {
                        "sports": [
                            {
                                "leagues": [
                                    {
                                        "teams": [
                                            {"team": {"id": "150", "abbreviation": "DUKE", "displayName": "Duke Blue Devils"}},
                                            {"team": {"id": "238", "abbreviation": "VAN", "displayName": "Vanderbilt Commodores"}},
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                if "dates=20261212" in url:
                    return {
                        "events": [
                            {
                                "id": "501",
                                "date": "2026-12-12T23:00:00Z",
                                "season": {"year": 2027, "type": 2},
                                "competitions": [
                                    {
                                        "date": "2026-12-12T23:00:00Z",
                                        "timeValid": True,
                                        "neutralSite": True,
                                        "status": {
                                            "period": 2,
                                            "type": {"name": "STATUS_FINAL", "state": "post", "completed": True, "detail": "Final"},
                                        },
                                        "competitors": [
                                            {"homeAway": "away", "score": "79", "team": {"id": "150", "abbreviation": "DUKE"}},
                                            {"homeAway": "home", "score": "73", "team": {"id": "238", "abbreviation": "VAN"}},
                                        ],
                                    }
                                ],
                            }
                        ]
                    }
                return {"events": []}

            # Verify `settle` scores game 501 EXACTLY ONCE using Frame 2's probability
            live_outcomes, live_issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn_dec12)
            self.assertEqual(live_issues, [])
            settled = settle_shadow_state_dir(sdir, outcomes=live_outcomes, unresolved_issues=live_issues)
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertEqual(settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 1)

            # Verify `backfill-ncaa` scores game 501 EXACTLY ONCE using Frame 2's probability
            bf = backfill_ncaa_outcomes_for_state_dir(
                sdir, fetch_live_outcomes=True, fetch_fn=fake_espn_dec12
            )
            self.assertEqual(bf["predicted_pregame_games"], 1)
            self.assertEqual(bf["reconciled_final_games"], 1)
            self.assertEqual(bf["unresolved_or_nonfinal_games"], 0)
            expected_p2 = batch_f2["predictions"][0]["predicted_away_win_prob"]
            self.assertAlmostEqual(
                bf["ncaa_calibration"]["reconciled_games"][0]["predicted_away_win_prob"],
                expected_p2,
                places=6,
            )

    def test_rest_days_and_b2b_use_broadcast_slate_dates_and_max_date_tiebreak(self) -> None:
        # P1-3:
        # Case A: 5:00 PM EST Dec 10 (2026-12-10T22:00:00Z, slate 2026-12-10) ->
        #         8:00 PM EST Dec 11 (2026-12-12T01:00:00Z, slate 2026-12-11) = 27h, consecutive US days -> rest_days=1, is_b2b=1
        # Case B: 9:00 PM EST Dec 10 (2026-12-11T02:00:00Z, slate 2026-12-10) ->
        #         full off-day Dec 11 ->
        #         2:00 PM EST Dec 12 (2026-12-12T19:00:00Z, slate 2026-12-12) = 41h -> rest_days=2, is_b2b=0
        def _mk_real_slate_game(
            ev_id: str,
            tip_utc: str,
            away_tid: str,
            away_ab: str,
            home_tid: str,
            home_ab: str,
            *,
            status: str = "final",
            away_score: int | None = 78,
            home_score: int | None = 72,
            neutral_site: bool = False,
            settled_utc_ms: int | None = None,
        ) -> NcaaScheduleGame:
            dt_parsed = parse_iso_utc_strict(tip_utc)
            assert dt_parsed is not None
            slate_iso = utc_ms_to_eastern_slate_date(int(round(dt_parsed.timestamp() * 1000)))
            return _make_game(
                "NCAAM",
                ev_id,
                slate_iso,
                tip_utc,
                away_tid,
                away_ab,
                home_tid,
                home_ab,
                status=status,
                neutral_site=neutral_site,
                away_score=away_score if status == "final" else None,
                home_score=home_score if status == "final" else None,
                settled_utc_ms=settled_utc_ms,
            )

        warmup = [
            _mk_real_slate_game("101", "2026-11-10T23:00:00Z", "150", "DUKE", "238", "VAN"),
            _mk_real_slate_game("102", "2026-11-15T23:00:00Z", "150", "DUKE", "238", "VAN"),
            _mk_real_slate_game("103", "2026-11-20T23:00:00Z", "153", "UNC", "2641", "TTU"),
            _mk_real_slate_game("104", "2026-11-25T23:00:00Z", "153", "UNC", "2641", "TTU"),
            _mk_real_slate_game("105", "2026-11-30T23:00:00Z", "153", "UNC", "2641", "TTU"),
        ]

        # Case A: DUKE & VAN play at 5:00 PM EST on Dec 10 (22:00Z); DUKE plays UNC at 8:00 PM EST on Dec 11 (Dec 12 01:00Z)
        g_5pm_dec10 = _mk_real_slate_game("201", "2026-12-10T22:00:00Z", "150", "DUKE", "238", "VAN")
        target_8pm_dec11 = _mk_real_slate_game(
            "202", "2026-12-12T01:00:00Z", "150", "DUKE", "153", "UNC", status="scheduled"
        )
        known_dec11 = int(parse_iso_utc_strict("2026-12-12T00:30:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        res_a = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=warmup + [g_5pm_dec10],
            target_games=[target_8pm_dec11],
            known_at_utc_ms=known_dec11,
        )
        feats_a = res_a["predictions"][0]["features"]
        self.assertEqual(feats_a["away_rest_days"], 1)
        self.assertEqual(feats_a["away_is_b2b"], 1)

        # Case B: DUKE & VAN play at 9:00 PM EST on Dec 10 (Dec 11 02:00Z, slate 2026-12-10);
        # DUKE has full off-day Dec 11, then plays at 2:00 PM EST on Dec 12 (Dec 12 19:00Z, slate 2026-12-12)
        g_9pm_dec10 = _mk_real_slate_game("301", "2026-12-11T02:00:00Z", "150", "DUKE", "238", "VAN")
        target_2pm_dec12 = _mk_real_slate_game(
            "302", "2026-12-12T19:00:00Z", "150", "DUKE", "153", "UNC", status="scheduled"
        )
        known_dec12 = int(parse_iso_utc_strict("2026-12-12T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        res_b = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=warmup + [g_9pm_dec10],
            target_games=[target_2pm_dec12],
            known_at_utc_ms=known_dec12,
        )
        feats_b = res_b["predictions"][0]["features"]
        self.assertEqual(feats_b["away_rest_days"], 2)
        self.assertEqual(feats_b["away_is_b2b"], 0)

        # Case C: Out-of-order `available_at_utc_ms` tie-break (`max(dates)` invariance) + neutral antisymmetry < 1e-12
        late_settled_ms = int(parse_iso_utc_strict("2026-12-12T05:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        early_settled_ms = int(parse_iso_utc_strict("2026-12-12T03:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        g_dec10_late_settle = _mk_real_slate_game(
            "401", "2026-12-10T23:00:00Z", "150", "DUKE", "238", "VAN", settled_utc_ms=late_settled_ms
        )
        g_dec11_early_settle = _mk_real_slate_game(
            "402", "2026-12-11T23:00:00Z", "150", "DUKE", "238", "VAN", settled_utc_ms=early_settled_ms
        )
        t_neutral_ab = _mk_real_slate_game(
            "403", "2026-12-12T20:00:00Z", "150", "DUKE", "153", "UNC", status="scheduled", neutral_site=True
        )
        t_neutral_ba = _mk_real_slate_game(
            "404", "2026-12-12T20:00:00Z", "153", "UNC", "150", "DUKE", status="scheduled", neutral_site=True
        )
        res_c = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=warmup + [g_dec10_late_settle, g_dec11_early_settle],
            target_games=[t_neutral_ab, t_neutral_ba],
            known_at_utc_ms=known_dec12,
        )
        by_eid = {p["espn_event_id"]: p for p in res_c["predictions"]}
        self.assertEqual(by_eid["403"]["features"]["away_rest_days"], 1)
        self.assertEqual(by_eid["403"]["features"]["away_is_b2b"], 1)
        self.assertLess(
            abs(
                by_eid["403"]["predicted_away_win_prob"]
                + by_eid["404"]["predicted_away_win_prob"]
                - 1.0
            ),
            1e-12,
        )

    def test_ncaa_output_collisions_fail_before_fetch_or_writes(self) -> None:
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = root / "state"
            tape = state / "snapshots.jsonl"
            manifest = root / "manifest.json"
            alias = root / "alias.json"
            alias.symlink_to(tape)
            for export, report in [
                (manifest, root / "child" / ".." / manifest.name),
                (tape, manifest),
                (alias, manifest),
                (manifest, alias),
                (state / "predictions.json", manifest),
                (manifest, state / "predictions.json"),
                (state / "shadow_ledger.json", manifest),
                (manifest, state / "shadow_ledger.json"),
            ]:
                with self.subTest(export=export, report=report), patch(
                    "python.nba_backtest.ncaa.fetch_espn_ncaa_d1_team_registry",
                    side_effect=AssertionError("unexpected fetch"),
                ), self.assertRaisesRegex(ValueError, "output path collision"):
                    cli_main([
                        "predict-ncaa", "--league", "NCAAM", "--date", "2026-12-27",
                        "--state-dir", str(state), "--monday-v3-out", str(export),
                        "--output-json", str(report),
                    ])
                self.assertFalse(state.exists())
                self.assertFalse(manifest.exists())

    def test_ncaa_case_aliases_fail_before_any_file_exists(self) -> None:
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = root / "state"
            report = root / "report.json"
            # Exercise the native volume on macOS and simulate it on case-sensitive CI.
            if not root.with_name(root.name.swapcase()).exists():
                validate_ncaa_output_paths(
                    state, output_json=report, monday_v3_out=root / "REPORT.json"
                )
                probe = patch("python.nba_backtest.ncaa._case_insensitive_parent", return_value=True)
                probe.start()
                self.addCleanup(probe.stop)
            for export, output in [
                (state / "SNAPSHOTS.JSONL", report),
                (root / "STATE" / "Shadow_Ledger.json", report),
                (state / "PREDICTIONS.JSON", report),
                (root / "REPORT.json", report),
                (root / "Café.json", root / "Cafe\u0301.json"),
                (root / "sTAtE" / "Events.Jsonl", report),
                (root / "manifest.json", root / "sTAtE" / "State.Json"),
                (state / "nested" / "manifest.json", report),
                (root / "sTAtE", report),
            ]:
                with self.subTest(export=export, output=output), patch(
                    "python.nba_backtest.ncaa.fetch_espn_ncaa_d1_team_registry",
                    side_effect=AssertionError("unexpected fetch"),
                ), self.assertRaisesRegex(ValueError, "output path collision"):
                    cli_main([
                        "predict-ncaa", "--league", "NCAAM", "--date", "2026-12-27",
                        "--state-dir", str(state), "--monday-v3-out", str(export),
                        "--output-json", str(output),
                    ])
                self.assertEqual(list(root.iterdir()), [])

    def test_ncaa_exports_pin_the_preflight_parent_during_acquisition(self) -> None:
        from unittest.mock import patch

        for swap_target in (False, True):
            with self.subTest(swap_target=swap_target), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                state = root / "state"
                target = root / "exports"
                target.mkdir()
                alias = root / "current"
                alias.symlink_to(target, target_is_directory=True)

                def swap_parent(*args: Any, **kwargs: Any) -> NcaaTeamRegistry:
                    if swap_target:
                        target.rename(root / "moved")
                        target.symlink_to(state, target_is_directory=True)
                    else:
                        alias.unlink()
                        alias.symlink_to(state, target_is_directory=True)
                    return _build_registry("NCAAM", [])

                command = [
                    "predict-ncaa", "--league", "NCAAM", "--date", "2026-12-27",
                    "--known-at", "2026-12-27T18:55:00Z", "--state-dir", str(state),
                    "--monday-v3-out", str(alias / "manifest.json"),
                    "--output-json", str(alias / "report.json"),
                ]
                with patch(
                    "python.nba_backtest.ncaa.fetch_espn_ncaa_d1_team_registry",
                    side_effect=swap_parent,
                ), patch(
                    "python.nba_backtest.ncaa.fetch_espn_ncaa_schedule_window", return_value=([], [])
                ), patch("builtins.print"):
                    if swap_target:
                        with self.assertRaisesRegex(ValueError, "path changed after preflight"):
                            cli_main(command)
                        self.assertFalse(state.exists())
                    else:
                        self.assertEqual(cli_main(command), 0)
                        snapshot = json.loads((target / "manifest.json").read_text())
                        report = json.loads((target / "report.json").read_text())
                        self.assertTrue(snapshot["ontology_write_blocked"])
                        self.assertEqual(
                            report["monday_v3_projection_sha256"], snapshot["projection_sha256"]
                        )
                self.assertFalse((state / "manifest.json").exists())
                self.assertFalse((state / "report.json").exists())

    def test_ncaa_atomic_exports_stay_in_pinned_parent_during_write(self) -> None:
        from unittest.mock import patch

        real_open, real_replace = os.open, os.replace
        for flag, filename in [("--monday-v3-out", "manifest.json"), ("--output-json", "report.json")]:
            for phase in ("create", "replace"):
                with self.subTest(flag=flag, phase=phase), tempfile.TemporaryDirectory() as td:
                    root = Path(td).resolve()
                    state = root / "state"
                    parent = root / "exports"
                    moved = root / "moved"
                    parent.mkdir()

                    def swap() -> None:
                        parent.rename(moved)
                        parent.symlink_to(state, target_is_directory=True)

                    def open_file(path, flags, *args, **kwargs):
                        fd = kwargs.get("dir_fd")
                        if phase == "create" and flags & os.O_CREAT and (
                            Path(path).parent == parent
                            or (fd is not None and os.path.samestat(os.fstat(fd), parent.stat()))
                        ):
                            swap()
                        return real_open(path, flags, *args, **kwargs)

                    def replace_file(src, dst, **kwargs):
                        if phase == "replace" and Path(dst).name == filename:
                            swap()
                        return real_replace(src, dst, **kwargs)

                    with patch(
                        "python.nba_backtest.ncaa.fetch_espn_ncaa_d1_team_registry",
                        return_value=_build_registry("NCAAM", []),
                    ), patch(
                        "python.nba_backtest.ncaa.fetch_espn_ncaa_schedule_window", return_value=([], [])
                    ), patch("os.open", open_file), patch("os.replace", replace_file), patch("builtins.print"):
                        self.assertEqual(cli_main([
                            "predict-ncaa", "--league", "NCAAM", "--date", "2026-12-27",
                            "--known-at", "2026-12-27T18:55:00Z", "--state-dir", str(state),
                            flag, str(parent / filename),
                        ]), 0)
                    self.assertTrue(parent.is_symlink())
                    self.assertEqual(
                        {p.name for p in state.iterdir()},
                        {"snapshots.jsonl", "shadow_ledger.json", "predictions.json"},
                    )
                    self.assertEqual(list(moved.iterdir()), [moved / filename])
                    self.assertTrue(json.loads((moved / filename).read_text())["is_replay"])

    def test_ncaa_fsync_failure_cleans_up_in_the_original_directory(self) -> None:
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            state, parent, moved = root / "state", root / "exports", root / "moved"
            state.mkdir()
            report = parent / "report.json"
            write_ncaa_export(report, {"games": 1}, state_dir=state)

            def fail_sync(fd: int) -> None:
                parent.rename(moved)
                parent.symlink_to(state, target_is_directory=True)
                raise OSError("sync failed")

            with patch("os.fsync", fail_sync), self.assertRaisesRegex(OSError, "sync failed"):
                write_ncaa_export(report, {"games": 2}, state_dir=state)
            self.assertEqual(list(state.iterdir()), [])
            self.assertEqual(list(moved.iterdir()), [moved / report.name])
            self.assertEqual(json.loads((moved / report.name).read_text()), {"games": 1})

    def test_ncaa_reports_cannot_overwrite_hardlinked_state(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            state = Path(td) / "state"
            state.mkdir()
            ledger = state / "shadow_ledger.json"
            ledger.write_text("existing ledger", encoding="utf-8")
            report = Path(td) / "report.json"
            report.hardlink_to(ledger)
            for command in [
                ["predict-ncaa", "--league", "NCAAM", "--date", "2026-12-27"],
                ["backfill-ncaa", "--fetch-live-outcomes"],
                ["backtest-ncaa", "--league", "NCAAM", "--eval-start-date", "2026-12-01",
                 "--end-date", "2026-12-27"],
            ]:
                with self.subTest(command=command[0]), self.assertRaisesRegex(
                    ValueError, "output path collision"
                ):
                    cli_main([*command, "--state-dir", str(state), "--output-json", str(report)])
                self.assertTrue(report.samefile(ledger))
                self.assertEqual(ledger.read_text(encoding="utf-8"), "existing ledger")

    def test_ncaa_atomic_report_preserves_manifest_at_tmp_sibling(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            report = Path(td) / "report.json"
            manifest = Path(td) / "report.json.tmp"
            write_json_canonical(manifest, {"ontology_write_blocked": True})
            write_json_canonical(report, {"games": 2})
            self.assertEqual(json.loads(manifest.read_text()), {"ontology_write_blocked": True})
            self.assertEqual(json.loads(report.read_text()), {"games": 2})
            with self.assertRaises(TypeError):
                write_json_canonical(report, {"invalid": object()})
            self.assertEqual(set(report.parent.iterdir()), {manifest, report})
            self.assertEqual(json.loads(report.read_text()), {"games": 2})

    def test_cli_and_runner_date_season_validation_fails_closed(self) -> None:
        # P2-1: Invalid date ranges and partial prior-season/target flags MUST raise ValueError
        def never_fetch(url: str) -> dict[str, Any]:
            raise AssertionError(f"Network fetch should not run on invalid date flags: {url}")

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "bad-state"
            # 1) season_start_date > target_start_date / eval_start_date
            with self.assertRaises(ValueError):
                run_ncaa_live_schedule_prediction(
                    "NCAAM",
                    target_start_date="2026-10-25",
                    target_end_date="2026-10-26",
                    season_start_date="2026-11-02",
                    state_dir=sdir,
                    fetch_fn=never_fetch,
                )
            with self.assertRaises(ValueError):
                run_ncaa_walkforward_backtest_and_backfill(
                    "NCAAW",
                    season_start_date="2026-12-10",
                    eval_start_date="2026-12-01",
                    end_date="2026-12-20",
                    fetch_fn=never_fetch,
                )
            # 2) prior_season_end >= season_start_date
            with self.assertRaises(ValueError):
                run_ncaa_live_schedule_prediction(
                    "NCAAM",
                    target_start_date="2026-12-01",
                    target_end_date="2026-12-01",
                    season_start_date="2026-11-02",
                    prior_season_range=("2025-11-03", "2026-11-02"),
                    state_dir=sdir,
                    fetch_fn=never_fetch,
                )
            # 3) CLI: --date combined with --start-date / --end-date
            with self.assertRaises(ValueError):
                cli_main(
                    [
                        "predict-ncaa",
                        "--league",
                        "NCAAM",
                        "--date",
                        "2026-12-27",
                        "--start-date",
                        "2026-12-27",
                        "--state-dir",
                        str(sdir),
                    ]
                )
            # 4) CLI: --prior-season-start without --prior-season-end (and vice versa)
            with self.assertRaises(ValueError):
                cli_main(
                    [
                        "predict-ncaa",
                        "--league",
                        "NCAAM",
                        "--date",
                        "2026-12-27",
                        "--prior-season-start",
                        "2025-11-03",
                        "--state-dir",
                        str(sdir),
                    ]
                )
            with self.assertRaises(ValueError):
                cli_main(
                    [
                        "backtest-ncaa",
                        "--league",
                        "NCAAW",
                        "--eval-start-date",
                        "2026-12-01",
                        "--end-date",
                        "2026-12-25",
                        "--prior-season-end",
                        "2026-04-08",
                    ]
                )


class TestRound2SurgicalRemediations(unittest.TestCase):
    def _setup_rescheduled_frame1_and_espn_mock(
        self,
    ) -> tuple[dict[str, Any], int, NcaaScheduleGame, Any]:
        hist = [
            _make_game(
                "NCAAM",
                f"10{i}",
                f"2026-11-{10+i:02d}",
                f"2026-11-{10+i:02d}T23:00:00Z",
                "150",
                "DUKE",
                "238",
                "VAN",
                status="final",
                away_score=82,
                home_score=71,
            )
            for i in range(4)
        ]
        g_dec10 = _make_game(
            "NCAAM",
            "501",
            "2026-12-10",
            "2026-12-10T23:00:00Z",
            "150",
            "DUKE",
            "238",
            "VAN",
            status="scheduled",
        )
        g_dec12_sched = _make_game(
            "NCAAM",
            "501",
            "2026-12-12",
            "2026-12-12T23:00:00Z",
            "150",
            "DUKE",
            "238",
            "VAN",
            status="scheduled",
        )
        known_f1 = int(parse_iso_utc_strict("2026-12-10T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        batch_f1 = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=hist,
            target_games=[g_dec10],
            known_at_utc_ms=known_f1,
        )

        def fake_espn_dec12_only(url: str) -> dict[str, Any]:
            if "/teams?" in url:
                return {
                    "sports": [
                        {
                            "leagues": [
                                {
                                    "teams": [
                                        {"team": {"id": "150", "abbreviation": "DUKE", "displayName": "Duke Blue Devils"}},
                                        {"team": {"id": "238", "abbreviation": "VAN", "displayName": "Vanderbilt Commodores"}},
                                    ]
                                }
                            ]
                        }
                    ]
                }
            if "dates=20261212" in url:
                return {
                    "events": [
                        {
                            "id": "501",
                            "date": "2026-12-12T23:00:00Z",
                            "season": {"year": 2027, "type": 2},
                            "competitions": [
                                {
                                    "date": "2026-12-12T23:00:00Z",
                                    "timeValid": True,
                                    "neutralSite": False,
                                    "status": {
                                        "period": 2,
                                        "type": {
                                            "name": "STATUS_FINAL",
                                            "state": "post",
                                            "completed": True,
                                            "detail": "Final",
                                        },
                                    },
                                    "competitors": [
                                        {"homeAway": "away", "score": "85", "team": {"id": "150", "abbreviation": "DUKE"}},
                                        {"homeAway": "home", "score": "77", "team": {"id": "238", "abbreviation": "VAN"}},
                                    ],
                                }
                            ],
                        }
                    ]
                }
            return {"events": []}

        return batch_f1, known_f1, g_dec12_sched, fake_espn_dec12_only

    @staticmethod
    def _append_custom_signed_frame(
        state_dir: Path,
        *,
        date_iso: str,
        captured_utc_ms: int,
        games: list[dict[str, Any]],
        skipped_games: list[dict[str, Any]] | None = None,
    ) -> str:
        snapshots_path = state_dir / "snapshots.jsonl"
        existing = verify_and_load_snapshots(snapshots_path) if snapshots_path.is_file() else []
        prev_sha = existing[-1]["frame_sha256"] if existing else ("0" * 64)
        skips = list(skipped_games or [])
        body = {
            "captured_utc_ms": captured_utc_ms,
            "content_sha256": sha256_jcs_value(
                {"date_iso": date_iso, "games": games, "skipped_games": skips}
            ),
            "date_iso": date_iso,
            "division": NCAAM_SPEC.division,
            "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
            "games": games,
            "league": "NCAAM",
            "model_id": NCAAM_SPEC.model_id,
            "model_version": NCAAM_SPEC.model_version,
            "prev_frame_sha256": prev_sha,
            "skip_reason_counts": {},
            "skipped_games": skips,
            "spec_params": NCAAM_SPEC.to_dict(),
            "spec_sha256": NCAAM_SPEC.sha256(),
            "spec_version": NCAAM_SPEC.spec_version,
        }
        frame_sha = sha256_jcs_value(body)
        signed = {**body, "frame_sha256": frame_sha}
        with snapshots_path.open("a", encoding="utf-8") as fh:
            fh.write(canonical_jcs_string(signed) + "\n")
        write_json_canonical(
            state_dir / "shadow_ledger.json",
            {
                "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
                "league": "NCAAM",
                "spec_version": NCAAM_SPEC.spec_version,
                "last_applied_frame_sha256": frame_sha,
                "open_maker_quotes": {},
                "filled_positions": [],
                "canceled_quotes": [],
            },
        )
        return frame_sha

    def test_mode1_post_tipoff_skip_frame2_propagates_rescheduled_date_to_settle_and_backfill(
        self,
    ) -> None:
        from unittest import mock

        batch_f1, known_f1, g_dec12_sched, fake_espn = self._setup_rescheduled_frame1_and_espn_mock()
        # Producer runs post-tipoff on Dec 12 (23:05Z >= 23:00Z): games=[], skipped_games=[501 on 2026-12-12]
        known_f2_post = int(parse_iso_utc_strict("2026-12-12T23:05:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        batch_f2_post = evaluate_ncaa_pregame_predictions(
            "NCAAM",
            season_games=[],
            target_games=[g_dec12_sched],
            known_at_utc_ms=known_f2_post,
        )
        self.assertEqual(batch_f2_post["predicted_game_count"], 0)
        self.assertEqual(batch_f2_post["skipped_game_count"], 1)
        self.assertEqual(
            batch_f2_post["skipped_games"][0]["skip_reason"], "known_at_not_before_tipoff"
        )

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "mode1-state"
            persist_ncaa_prediction_state_dir(
                sdir, batch_f1, captured_utc_ms=known_f1, date_iso="2026-12-10"
            )
            persist_ncaa_prediction_state_dir(
                sdir, batch_f2_post, captured_utc_ms=known_f2_post, date_iso="2026-12-12"
            )

            # 1) `backfill-ncaa --fetch-live-outcomes` queries Dec 12 and reconciles 1/1
            bf = backfill_ncaa_outcomes_for_state_dir(
                sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
            )
            self.assertEqual(bf["predicted_pregame_games"], 1)
            self.assertEqual(bf["reconciled_final_games"], 1)
            self.assertEqual(bf["unresolved_outcome_issues"], [])

            # 2) `cli.py settle --fetch-live-outcomes` ALSO queries Dec 12 via `observed_slate_dates`
            # and reconciles 1/1 with 0 `game_not_found_on_espn`!
            settle_out = Path(td) / "mode1-settle.json"
            with mock.patch("python.nba_backtest.settlement.fetch_json_https", side_effect=fake_espn):
                # Re-bind default arg via patched wrapper in cli or direct call check:
                meta = extract_games_meta_from_state_dir(sdir)
                self.assertEqual(len(meta), 1)
                self.assertEqual(meta[0]["poly_slug"], "ncaam-duke-van-2026-12-10-501")
                self.assertIn("2026-12-12", meta[0]["observed_slate_dates"])
                outcomes, issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn)
                self.assertEqual(issues, [])
                self.assertEqual(len(outcomes), 1)

            with mock.patch(
                "python.nba_backtest.cli.resolve_live_outcomes_for_games",
                side_effect=lambda gm: resolve_live_outcomes_for_games(gm, fetch_fn=fake_espn),
            ):
                rc = cli_main(
                    [
                        "settle",
                        "--state-dir",
                        str(sdir),
                        "--fetch-live-outcomes",
                        "--output-json",
                        str(settle_out),
                    ]
                )
            self.assertEqual(rc, 0)
            settled = json.loads(settle_out.read_text(encoding="utf-8"))
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertEqual(settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 1)
            self.assertEqual(settled["unresolved_outcome_issues"], [])

    def test_mode2_in_play_frame2_row_never_evicts_frame1_valid_pregame(self) -> None:
        batch_f1, known_f1, _, fake_espn = self._setup_rescheduled_frame1_and_espn_mock()
        p1 = batch_f1["predictions"][0]
        p1_prob = float(p1["predicted_away_win_prob"])

        in_play_row = {
            **p1,
            "poly_slug": "ncaam-duke-van-2026-12-12-501",
            "date_iso": "2026-12-12",
            "date_utc": "2026-12-12",
            "clock_window": "in_play",
            "predicted_away_win_prob": 0.99,
            "away_report": {**p1["away_report"], "fair_prob_l2": 0.99},
        }
        self.assertFalse(_is_valid_pregame_forecast_row(in_play_row))

        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "mode2-state"
            persist_ncaa_prediction_state_dir(
                sdir, batch_f1, captured_utc_ms=known_f1, date_iso="2026-12-10"
            )
            self._append_custom_signed_frame(
                sdir,
                date_iso="2026-12-12",
                captured_utc_ms=known_f1 + 172_800_000,
                games=[in_play_row],
            )

            meta = extract_games_meta_from_state_dir(sdir)
            self.assertEqual(len(meta), 1)
            self.assertEqual(meta[0]["poly_slug"], "ncaam-duke-van-2026-12-10-501")
            outcomes, issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn)
            self.assertEqual(issues, [])

            settled = settle_shadow_state_dir(sdir, outcomes=outcomes, unresolved_issues=issues)
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertAlmostEqual(
                settled["forecast_metrics"]["models"]["fair_prob_l2"]["brier"],
                round((p1_prob - 1.0) ** 2, 6),
                places=6,
            )

            bf = backfill_ncaa_outcomes_for_state_dir(
                sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
            )
            self.assertEqual(bf["predicted_pregame_games"], 1)
            self.assertEqual(bf["reconciled_final_games"], 1)
            self.assertEqual(bf["unresolved_outcome_issues"], [])
            self.assertAlmostEqual(
                bf["ncaa_calibration"]["reconciled_games"][0]["predicted_away_win_prob"],
                p1_prob,
                places=6,
            )

    def test_mode3_forged_post_tipoff_pregame_safe_row_rejected_in_eviction_and_standalone(
        self,
    ) -> None:
        batch_f1, known_f1, _, fake_espn = self._setup_rescheduled_frame1_and_espn_mock()
        p1 = batch_f1["predictions"][0]
        p1_prob = float(p1["predicted_away_win_prob"])

        tip_dec12_ms = int(parse_iso_utc_strict("2026-12-12T23:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        forged_leaked_row = {
            **p1,
            "poly_slug": "ncaam-duke-van-2026-12-12-501",
            "date_iso": "2026-12-12",
            "date_utc": "2026-12-12",
            "clock_window": "pre_game_safe",
            "tipoff_utc": "2026-12-12T23:00:00Z",
            "tipoff_utc_ms": tip_dec12_ms,
            "known_at_utc": "2026-12-12T23:05:00Z",
            "known_at_utc_ms": tip_dec12_ms + 300_000,
            "predicted_away_win_prob": 0.999,
            "away_report": {**p1["away_report"], "fair_prob_l2": 0.999},
        }
        self.assertFalse(_is_valid_pregame_forecast_row(forged_leaked_row))
        self.assertFalse(
            _is_valid_pregame_forecast_row(
                {**forged_leaked_row, "known_at_utc_ms": tip_dec12_ms}
            )
        )

        # Part A: Multi-frame — Frame 2 post-tipoff row MUST NOT evict Frame 1!
        with tempfile.TemporaryDirectory() as td:
            sdir = Path(td) / "mode3-multiframe"
            persist_ncaa_prediction_state_dir(
                sdir, batch_f1, captured_utc_ms=known_f1, date_iso="2026-12-10"
            )
            self._append_custom_signed_frame(
                sdir,
                date_iso="2026-12-12",
                captured_utc_ms=tip_dec12_ms + 300_000,
                games=[forged_leaked_row],
            )

            meta = extract_games_meta_from_state_dir(sdir)
            self.assertEqual(len(meta), 1)
            self.assertEqual(meta[0]["poly_slug"], "ncaam-duke-van-2026-12-10-501")
            outcomes, issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn)
            self.assertEqual(issues, [])

            settled = settle_shadow_state_dir(sdir, outcomes=outcomes, unresolved_issues=issues)
            self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertAlmostEqual(
                settled["forecast_metrics"]["models"]["fair_prob_l2"]["brier"],
                round((p1_prob - 1.0) ** 2, 6),
                places=6,
            )

            bf = backfill_ncaa_outcomes_for_state_dir(
                sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
            )
            self.assertEqual(bf["predicted_pregame_games"], 1)
            self.assertEqual(bf["reconciled_final_games"], 1)
            self.assertAlmostEqual(
                bf["ncaa_calibration"]["reconciled_games"][0]["predicted_away_win_prob"],
                p1_prob,
                places=6,
            )

            # Part B: Standalone state_dir containing ONLY a post-tipoff row MUST score 0!
            standalone_dir = Path(td) / "mode3-standalone-leaked"
            standalone_dir.mkdir(parents=True, exist_ok=True)
            self._append_custom_signed_frame(
                standalone_dir,
                date_iso="2026-12-12",
                captured_utc_ms=tip_dec12_ms + 300_000,
                games=[forged_leaked_row],
            )
            leaked_out = {
                "ncaam-duke-van-2026-12-12-501": GameOutcome(
                    poly_slug="ncaam-duke-van-2026-12-12-501",
                    date_iso="2026-12-12",
                    away_team="NCAAM:150",
                    home_team="NCAAM:238",
                    winner_team="NCAAM:150",
                    away_score=85,
                    home_score=77,
                    status="final",
                    authoritative_tipoff_utc_ms=tip_dec12_ms,
                    game_id="ncaam:espn:501",
                )
            }
            standalone_settled = settle_shadow_state_dir(standalone_dir, outcomes=leaked_out)
            self.assertEqual(standalone_settled["forecast_metrics"]["settled_pregame_games"], 0)
            self.assertEqual(
                standalone_settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 0
            )
            direct_fm = compute_forecast_metrics(
                {"ncaam-duke-van-2026-12-12-501": forged_leaked_row}, leaked_out
            )
            self.assertEqual(direct_fm["settled_pregame_games"], 0)
            self.assertEqual(direct_fm["models"]["fair_prob_l2"]["n"], 0)

            standalone_bf = backfill_ncaa_outcomes_for_state_dir(
                standalone_dir, fetch_live_outcomes=True, fetch_fn=fake_espn
            )
            self.assertEqual(standalone_bf["predicted_pregame_games"], 0)
            self.assertEqual(standalone_bf["reconciled_final_games"], 0)

    def test_mode4_malformed_probability_frame2_never_evicts_frame1_valid_pregame(self) -> None:
        batch_f1, known_f1, _, fake_espn = self._setup_rescheduled_frame1_and_espn_mock()
        p1 = batch_f1["predictions"][0]
        p1_prob = float(p1["predicted_away_win_prob"])

        tip_dec12_ms = int(parse_iso_utc_strict("2026-12-12T23:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        known_dec12_ms = tip_dec12_ms - 180_000

        base_f2 = {
            **p1,
            "poly_slug": "ncaam-duke-van-2026-12-12-501",
            "date_iso": "2026-12-12",
            "date_utc": "2026-12-12",
            "clock_window": "pre_game_safe",
            "tipoff_utc": "2026-12-12T23:00:00Z",
            "tipoff_utc_ms": tip_dec12_ms,
            "known_at_utc": "2026-12-12T22:57:00Z",
            "known_at_utc_ms": known_dec12_ms,
        }
        malformed_none = {
            **base_f2,
            "predicted_away_win_prob": None,
            "away_report": {**p1["away_report"], "fair_prob_l2": None},
        }
        malformed_oob = {
            **base_f2,
            "predicted_away_win_prob": 1.5,
            "away_report": {**p1["away_report"], "fair_prob_l2": 1.5},
        }
        malformed_nan = {
            **base_f2,
            "predicted_away_win_prob": float("nan"),
            "away_report": {**p1["away_report"], "fair_prob_l2": float("nan")},
        }
        self.assertFalse(_is_valid_pregame_forecast_row(malformed_none))
        self.assertFalse(_is_valid_pregame_forecast_row(malformed_oob))
        self.assertFalse(_is_valid_pregame_forecast_row(malformed_nan))

        for idx, bad_row in enumerate((malformed_none, malformed_oob)):
            with tempfile.TemporaryDirectory() as td:
                sdir = Path(td) / f"mode4-{idx}"
                persist_ncaa_prediction_state_dir(
                    sdir, batch_f1, captured_utc_ms=known_f1, date_iso="2026-12-10"
                )
                self._append_custom_signed_frame(
                    sdir,
                    date_iso="2026-12-12",
                    captured_utc_ms=known_dec12_ms,
                    games=[bad_row],
                )
                meta = extract_games_meta_from_state_dir(sdir)
                self.assertEqual(len(meta), 1)
                self.assertEqual(meta[0]["poly_slug"], "ncaam-duke-van-2026-12-10-501")
                outcomes, issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn)
                self.assertEqual(issues, [])

                settled = settle_shadow_state_dir(sdir, outcomes=outcomes, unresolved_issues=issues)
                self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
                self.assertEqual(
                    settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 1
                )
                self.assertAlmostEqual(
                    settled["forecast_metrics"]["models"]["fair_prob_l2"]["brier"],
                    round((p1_prob - 1.0) ** 2, 6),
                    places=6,
                )

                bf = backfill_ncaa_outcomes_for_state_dir(
                    sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
                )
                self.assertEqual(bf["predicted_pregame_games"], 1)
                self.assertEqual(bf["reconciled_final_games"], 1)
                self.assertAlmostEqual(
                    bf["ncaa_calibration"]["reconciled_games"][0]["predicted_away_win_prob"],
                    p1_prob,
                    places=6,
                )


class TestRound3CoordinatorReviewRemediations(unittest.TestCase):
    """Covers authoritative tipoff revision guards, strict game_id matching, and post-fetch clock separation across BOTH NCAAM and NCAAW."""

    @staticmethod
    def _build_state_dir_for_league(
        td: Path,
        league: str,
        *,
        ev_id: str,
        sched_tipoff_utc: str,
        known_at_utc: str,
    ) -> tuple[Path, dict[str, Any]]:
        hist = [
            _make_game(
                league,
                f"10{i}",
                f"2026-11-{10+i:02d}",
                f"2026-11-{10+i:02d}T22:00:00Z",
                "150",
                "DUKE",
                "238",
                "VAN",
                status="final",
                away_score=80,
                home_score=70,
            )
            for i in range(4)
        ]
        sched_dt = parse_iso_utc_strict(sched_tipoff_utc)
        known_dt = parse_iso_utc_strict(known_at_utc)
        assert sched_dt is not None and known_dt is not None
        slate_iso = utc_ms_to_eastern_slate_date(int(round(sched_dt.timestamp() * 1000)))
        known_ms = int(round(known_dt.timestamp() * 1000))
        target = _make_game(
            league,
            ev_id,
            slate_iso,
            sched_tipoff_utc,
            "150",
            "DUKE",
            "238",
            "VAN",
            status="scheduled",
        )
        batch = evaluate_ncaa_pregame_predictions(
            league,
            season_games=hist,
            target_games=[target],
            known_at_utc_ms=known_ms,
        )
        sdir = td / f"{league.lower()}-{ev_id}"
        persist_ncaa_prediction_state_dir(
            sdir,
            batch,
            captured_utc_ms=known_ms,
            date_iso=slate_iso,
        )
        return sdir, batch["predictions"][0]

    @staticmethod
    def _make_espn_final_router(
        *,
        ev_id: str,
        final_tipoff_utc: str | None,
        time_valid: bool = True,
        away_tid: str = "150",
        away_abbr: str = "DUKE",
        home_tid: str = "238",
        home_abbr: str = "VAN",
        away_score: int = 84,
        home_score: int = 76,
    ) -> Any:
        def _fetch(url: str) -> dict[str, Any]:
            if "/teams?" in url:
                return {
                    "sports": [
                        {
                            "leagues": [
                                {
                                    "teams": [
                                        {"team": {"id": away_tid, "abbreviation": away_abbr, "displayName": f"{away_abbr} Team"}},
                                        {"team": {"id": home_tid, "abbreviation": home_abbr, "displayName": f"{home_abbr} Team"}},
                                    ]
                                }
                            ]
                        }
                    ]
                }
            if "dates=20261210" in url:
                comp: dict[str, Any] = {
                    "timeValid": time_valid,
                    "neutralSite": False,
                    "status": {
                        "period": 2,
                        "type": {
                            "name": "STATUS_FINAL",
                            "state": "post",
                            "completed": True,
                            "detail": "Final",
                        },
                    },
                    "competitors": [
                        {"homeAway": "away", "score": str(away_score), "team": {"id": away_tid, "abbreviation": away_abbr}},
                        {"homeAway": "home", "score": str(home_score), "team": {"id": home_tid, "abbreviation": home_abbr}},
                    ],
                }
                ev: dict[str, Any] = {
                    "id": ev_id,
                    "season": {"year": 2027, "type": 2},
                    "competitions": [comp],
                }
                if final_tipoff_utc is not None:
                    ev["date"] = final_tipoff_utc
                    comp["date"] = final_tipoff_utc
                return {"events": [ev]}
            return {"events": []}

        return _fetch

    def test_early_and_equal_authoritative_tipoff_rejected_across_ncaam_and_ncaaw(self) -> None:
        from unittest import mock
        from python.nba_backtest.ncaa import compute_ncaa_calibration_summary

        # Test BOTH early tipoff (20:00Z sched -> 19:00Z pred -> 18:00Z actual final)
        # AND equal tipoff (20:00Z sched -> 19:00Z pred -> 19:00Z actual final)
        # across BOTH NCAAM and NCAAW, in BOTH live ESPN fetch and offline outcomes.json paths!
        for league in ("NCAAM", "NCAAW"):
            for case_label, actual_final_iso in (
                ("early", "2026-12-10T18:00:00Z"),
                ("equal", "2026-12-10T19:00:00Z"),
            ):
                with self.subTest(league=league, case=case_label):
                    with tempfile.TemporaryDirectory() as td_raw:
                        td = Path(td_raw)
                        sdir, pred = self._build_state_dir_for_league(
                            td,
                            league,
                            ev_id="7101",
                            sched_tipoff_utc="2026-12-10T20:00:00Z",
                            known_at_utc="2026-12-10T19:00:00Z",
                        )
                        fake_espn = self._make_espn_final_router(
                            ev_id="7101",
                            final_tipoff_utc=actual_final_iso,
                        )

                        # 1) Live ESPN `backfill-ncaa --fetch-live-outcomes`
                        bf_live = backfill_ncaa_outcomes_for_state_dir(
                            sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
                        )
                        self.assertEqual(bf_live["predicted_pregame_games"], 1)
                        self.assertEqual(bf_live["reconciled_final_games"], 0)
                        self.assertEqual(
                            bf_live["settlement_forecast_metrics"]["settled_pregame_games"], 0
                        )
                        self.assertEqual(
                            bf_live["settlement_forecast_metrics"]["models"]["fair_prob_l2"]["n"],
                            0,
                        )
                        self.assertEqual(len(bf_live["unresolved_outcome_issues"]), 1)
                        self.assertEqual(
                            bf_live["unresolved_outcome_issues"][0]["reason"],
                            "prediction_not_before_authoritative_tipoff",
                        )

                        # 2) Live ESPN `cli.py settle --fetch-live-outcomes`
                        settle_live_path = td / "settle-live.json"
                        with mock.patch(
                            "python.nba_backtest.cli.resolve_live_outcomes_for_games",
                            side_effect=lambda gm: resolve_live_outcomes_for_games(
                                gm, fetch_fn=fake_espn
                            ),
                        ):
                            rc = cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--fetch-live-outcomes",
                                    "--output-json",
                                    str(settle_live_path),
                                ]
                            )
                        self.assertEqual(rc, 0)
                        settled_live = json.loads(settle_live_path.read_text(encoding="utf-8"))
                        self.assertEqual(
                            settled_live["forecast_metrics"]["settled_pregame_games"], 0
                        )
                        self.assertEqual(
                            settled_live["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 0
                        )
                        self.assertEqual(len(settled_live["unresolved_outcome_issues"]), 1)
                        self.assertEqual(
                            settled_live["unresolved_outcome_issues"][0]["reason"],
                            "prediction_not_before_authoritative_tipoff",
                        )

                        # 3) Offline `--outcomes-json` path in BOTH `cli.py settle` and `cli.py backfill-ncaa`
                        actual_ms = int(
                            round(parse_iso_utc_strict(actual_final_iso).timestamp() * 1000)  # type: ignore[union-attr]
                        )
                        offline_out = GameOutcome(
                            poly_slug=str(pred["poly_slug"]),
                            date_iso="2026-12-10",
                            away_team=f"{league}:150",
                            home_team=f"{league}:238",
                            winner_team=f"{league}:150",
                            away_score=84,
                            home_score=76,
                            espn_verified=True,
                            status="final",
                            authoritative_tipoff_utc_ms=actual_ms,
                            game_id=str(pred["game_id"]),
                        )
                        outcomes_path = td / "outcomes.json"
                        outcomes_path.write_text(
                            json.dumps([offline_out.to_dict()]), encoding="utf-8"
                        )
                        settle_off_path = td / "settle-off.json"
                        bf_off_path = td / "bf-off.json"
                        self.assertEqual(
                            cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(settle_off_path),
                                ]
                            ),
                            0,
                        )
                        self.assertEqual(
                            cli_main(
                                [
                                    "backfill-ncaa",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(bf_off_path),
                                ]
                            ),
                            0,
                        )
                        settled_off = json.loads(settle_off_path.read_text(encoding="utf-8"))
                        bf_off = json.loads(bf_off_path.read_text(encoding="utf-8"))
                        self.assertEqual(
                            settled_off["forecast_metrics"]["settled_pregame_games"], 0
                        )
                        self.assertEqual(bf_off["reconciled_final_games"], 0)
                        self.assertEqual(
                            settled_off["unresolved_outcome_issues"][0]["reason"],
                            "prediction_not_before_authoritative_tipoff",
                        )
                        self.assertEqual(
                            bf_off["unresolved_outcome_issues"][0]["reason"],
                            "prediction_not_before_authoritative_tipoff",
                        )

                        # 4) Direct `compute_forecast_metrics` & `compute_ncaa_calibration_summary`
                        fm = compute_forecast_metrics(
                            {str(pred["poly_slug"]): pred}, {str(pred["poly_slug"]): offline_out}
                        )
                        cal = compute_ncaa_calibration_summary(
                            {str(pred["poly_slug"]): pred}, {str(pred["poly_slug"]): offline_out}
                        )
                        self.assertEqual(fm["settled_pregame_games"], 0)
                        self.assertEqual(fm["models"]["fair_prob_l2"]["n"], 0)
                        self.assertEqual(cal["reconciled_game_count"], 0)

    def test_delayed_authoritative_tipoff_accepted_across_ncaam_and_ncaaw(self) -> None:
        from unittest import mock

        # Both required delayed scenarios across BOTH NCAAM and NCAAW:
        # (a) 18:00Z sched -> 17:00Z pred -> 19:00Z actual final
        # (b) 20:00Z sched -> 19:00Z pred -> 21:00Z actual final
        for league in ("NCAAM", "NCAAW"):
            for sched_iso, known_iso, final_iso in (
                ("2026-12-10T18:00:00Z", "2026-12-10T17:00:00Z", "2026-12-10T19:00:00Z"),
                ("2026-12-10T20:00:00Z", "2026-12-10T19:00:00Z", "2026-12-10T21:00:00Z"),
            ):
                with self.subTest(league=league, sched=sched_iso, final=final_iso):
                    with tempfile.TemporaryDirectory() as td_raw:
                        td = Path(td_raw)
                        sdir, _ = self._build_state_dir_for_league(
                            td,
                            league,
                            ev_id="7201",
                            sched_tipoff_utc=sched_iso,
                            known_at_utc=known_iso,
                        )
                        fake_espn = self._make_espn_final_router(
                            ev_id="7201",
                            final_tipoff_utc=final_iso,
                        )
                        bf = backfill_ncaa_outcomes_for_state_dir(
                            sdir, fetch_live_outcomes=True, fetch_fn=fake_espn
                        )
                        self.assertEqual(bf["reconciled_final_games"], 1)
                        self.assertEqual(bf["unresolved_outcome_issues"], [])
                        self.assertEqual(
                            bf["ncaa_calibration"]["reconciled_games"][0][
                                "authoritative_tipoff_utc"
                            ],
                            final_iso,
                        )

                        settle_path = td / "settle-delayed.json"
                        with mock.patch(
                            "python.nba_backtest.cli.resolve_live_outcomes_for_games",
                            side_effect=lambda gm: resolve_live_outcomes_for_games(
                                gm, fetch_fn=fake_espn
                            ),
                        ):
                            rc = cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--fetch-live-outcomes",
                                    "--output-json",
                                    str(settle_path),
                                ]
                            )
                        self.assertEqual(rc, 0)
                        settled = json.loads(settle_path.read_text(encoding="utf-8"))
                        self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
                        self.assertEqual(
                            settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 1
                        )
                        self.assertEqual(settled["unresolved_outcome_issues"], [])

    def test_missing_authoritative_tipoff_fails_closed_across_ncaam_and_ncaaw(self) -> None:
        for league in ("NCAAM", "NCAAW"):
            with self.subTest(league=league):
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)
                    sdir, pred = self._build_state_dir_for_league(
                        td,
                        league,
                        ev_id="7301",
                        sched_tipoff_utc="2026-12-10T20:00:00Z",
                        known_at_utc="2026-12-10T19:00:00Z",
                    )

                    # 1) Offline outcome with `authoritative_tipoff_utc_ms = None` -> fail closed!
                    missing_tip_out = GameOutcome(
                        poly_slug=str(pred["poly_slug"]),
                        date_iso="2026-12-10",
                        away_team=f"{league}:150",
                        home_team=f"{league}:238",
                        winner_team=f"{league}:150",
                        away_score=84,
                        home_score=76,
                        espn_verified=True,
                        status="final",
                        authoritative_tipoff_utc_ms=None,
                        game_id=str(pred["game_id"]),
                    )
                    outcomes_path = td / "outcomes-missing-tip.json"
                    outcomes_path.write_text(
                        json.dumps([missing_tip_out.to_dict()]), encoding="utf-8"
                    )
                    settle_out_path = td / "settle-missing-tip.json"
                    bf_out_path = td / "bf-missing-tip.json"
                    self.assertEqual(
                        cli_main(
                            [
                                "settle",
                                "--state-dir",
                                str(sdir),
                                "--outcomes-json",
                                str(outcomes_path),
                                "--output-json",
                                str(settle_out_path),
                            ]
                        ),
                        0,
                    )
                    self.assertEqual(
                        cli_main(
                            [
                                "backfill-ncaa",
                                "--state-dir",
                                str(sdir),
                                "--outcomes-json",
                                str(outcomes_path),
                                "--output-json",
                                str(bf_out_path),
                            ]
                        ),
                        0,
                    )
                    settled = json.loads(settle_out_path.read_text(encoding="utf-8"))
                    bf = json.loads(bf_out_path.read_text(encoding="utf-8"))
                    self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 0)
                    self.assertEqual(
                        settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 0
                    )
                    self.assertEqual(
                        settled["unresolved_outcome_issues"][0]["reason"],
                        "missing_authoritative_tipoff",
                    )
                    self.assertEqual(bf["reconciled_final_games"], 0)
                    self.assertEqual(
                        bf["unresolved_outcome_issues"][0]["reason"],
                        "missing_authoritative_tipoff",
                    )

                    # 2) Live ESPN final scoreboard with `timeValid=False` -> `missing_authoritative_tipoff`
                    # (or `tbd_unscheduled` status if `classify_espn_ncaa_game_status` marks final before timeValid;
                    # test direct `NcaaScheduleGame` with `status="final", tipoff_utc_ms=None`)
                    spec = NCAAM_SPEC if league == "NCAAM" else NCAAW_SPEC
                    sg_no_tip = _make_game(
                        league,
                        "7301",
                        "2026-12-10",
                        None,
                        "150",
                        "DUKE",
                        "238",
                        "VAN",
                        status="final",
                        away_score=84,
                        home_score=76,
                    )
                    res_no_tip, issues_no_tip = resolve_ncaa_outcomes_from_schedule_games(
                        [pred], [sg_no_tip], spec=spec
                    )
                    self.assertEqual(res_no_tip, {})
                    self.assertEqual(len(issues_no_tip), 1)
                    self.assertEqual(issues_no_tip[0]["reason"], "missing_authoritative_tipoff")

    def test_strict_game_id_matching_prevents_same_team_cross_id_fallback_for_ncaam_and_ncaaw(
        self,
    ) -> None:
        from dataclasses import replace

        for league in ("NCAAM", "NCAAW"):
            with self.subTest(league=league):
                spec = NCAAM_SPEC if league == "NCAAM" else NCAAW_SPEC
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)
                    # Prediction is for event 9001 (`ncaam:espn:9001` / `ncaaw:espn:9001`)
                    sdir, pred_9001 = self._build_state_dir_for_league(
                        td,
                        league,
                        ev_id="9001",
                        sched_tipoff_utc="2026-12-10T20:00:00Z",
                        known_at_utc="2026-12-10T19:00:00Z",
                    )

                    # Live ESPN has ONLY event 9002 (same teams DUKE@VAN, same date 2026-12-10!)
                    fake_espn_9002 = self._make_espn_final_router(
                        ev_id="9002",
                        final_tipoff_utc="2026-12-10T21:00:00Z",
                    )
                    bf = backfill_ncaa_outcomes_for_state_dir(
                        sdir, fetch_live_outcomes=True, fetch_fn=fake_espn_9002
                    )
                    self.assertEqual(bf["reconciled_final_games"], 0)
                    self.assertEqual(
                        bf["settlement_forecast_metrics"]["settled_pregame_games"], 0
                    )
                    self.assertEqual(len(bf["unresolved_outcome_issues"]), 1)
                    self.assertEqual(
                        bf["unresolved_outcome_issues"][0]["reason"], "game_not_found_on_espn"
                    )

                    meta = extract_games_meta_from_state_dir(sdir)
                    outs, issues = resolve_live_outcomes_for_games(meta, fetch_fn=fake_espn_9002)
                    self.assertEqual(outs, {})
                    self.assertEqual(issues[0]["reason"], "game_not_found_on_espn")

                    # Even if schedule game 9002 were artificially forged with 9001's exact `poly_slug`,
                    # non-empty `game_id` ("...:9001") MUST NOT fall back to `by_slug`!
                    sg_9002_same_slug = replace(
                        _make_game(
                            league,
                            "9002",
                            "2026-12-10",
                            "2026-12-10T21:00:00Z",
                            "150",
                            "DUKE",
                            "238",
                            "VAN",
                            status="final",
                            away_score=84,
                            home_score=76,
                        ),
                        poly_slug=str(pred_9001["poly_slug"]),
                    )
                    res_forged, iss_forged = resolve_ncaa_outcomes_from_schedule_games(
                        [pred_9001], [sg_9002_same_slug], spec=spec
                    )
                    self.assertEqual(res_forged, {})
                    self.assertEqual(iss_forged[0]["reason"], "game_not_found_on_espn")

                    # Legacy `game_id=None` path:
                    # (a) Unique slug match succeeds!
                    legacy_meta = {
                        **pred_9001,
                        "game_id": None,
                        "poly_slug": f"{league.lower()}-duke-van-2026-12-10",
                    }
                    sg_9001 = _make_game(
                        league,
                        "9001",
                        "2026-12-10",
                        "2026-12-10T20:00:00Z",
                        "150",
                        "DUKE",
                        "238",
                        "VAN",
                        status="final",
                        away_score=84,
                        home_score=76,
                    )
                    sg_9002 = _make_game(
                        league,
                        "9002",
                        "2026-12-10",
                        "2026-12-10T22:30:00Z",
                        "150",
                        "DUKE",
                        "238",
                        "VAN",
                        status="final",
                        away_score=79,
                        home_score=81,
                    )
                    res_unique, iss_unique = resolve_ncaa_outcomes_from_schedule_games(
                        [legacy_meta], [sg_9001], spec=spec
                    )
                    self.assertEqual(iss_unique, [])
                    self.assertEqual(len(res_unique), 1)

                    # (b) Ambiguous 2-game doubleheader slug match fails closed (`ambiguous_slug_match`)!
                    res_ambig, iss_ambig = resolve_ncaa_outcomes_from_schedule_games(
                        [legacy_meta], [sg_9001, sg_9002], spec=spec
                    )
                    self.assertEqual(res_ambig, {})
                    self.assertEqual(iss_ambig[0]["reason"], "ambiguous_slug_match")

                    # Also test exact duplicate `poly_slug` ambiguity when `game_id` is empty string
                    sg_9002_dup_exact = replace(sg_9002, poly_slug=sg_9001.poly_slug)
                    res_ambig2, iss_ambig2 = resolve_ncaa_outcomes_from_schedule_games(
                        [{**pred_9001, "game_id": "", "poly_slug": sg_9001.poly_slug}],
                        [sg_9001, sg_9002_dup_exact],
                        spec=spec,
                    )
                    self.assertEqual(res_ambig2, {})
                    self.assertEqual(iss_ambig2[0]["reason"], "ambiguous_slug_match")

    def test_live_post_fetch_wall_clock_guard_and_replay_clock_separation(self) -> None:
        for league in ("NCAAM", "NCAAW"):
            with self.subTest(league=league):
                fetch_calls = 0

                def _mk_sb_ev(eid: str, iso_utc: str, *, final: bool) -> dict[str, Any]:
                    return {
                        "id": eid,
                        "date": iso_utc,
                        "season": {"year": 2027, "type": 2},
                        "competitions": [
                            {
                                "date": iso_utc,
                                "timeValid": True,
                                "neutralSite": False,
                                "status": {
                                    "period": 2 if final else 0,
                                    "type": {
                                        "name": "STATUS_FINAL" if final else "STATUS_SCHEDULED",
                                        "state": "post" if final else "pre",
                                        "completed": final,
                                        "detail": "Final" if final else "Scheduled",
                                    },
                                },
                                "competitors": [
                                    {"homeAway": "away", "score": "82" if final else "0", "team": {"id": "150", "abbreviation": "DUKE"}},
                                    {"homeAway": "home", "score": "74" if final else "0", "team": {"id": "238", "abbreviation": "VAN"}},
                                ],
                            }
                        ],
                    }

                def slow_espn_fetch(url: str) -> dict[str, Any]:
                    nonlocal fetch_calls
                    fetch_calls += 1
                    if "/teams?" in url:
                        return {
                            "sports": [
                                {
                                    "leagues": [
                                        {
                                            "teams": [
                                                {"team": {"id": "150", "abbreviation": "DUKE", "displayName": "Duke"}},
                                                {"team": {"id": "238", "abbreviation": "VAN", "displayName": "Vanderbilt"}},
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    if "dates=20261201" in url:
                        return {"events": [_mk_sb_ev("101", "2026-12-01T20:00:00Z", final=True)]}
                    if "dates=20261205" in url:
                        return {"events": [_mk_sb_ev("102", "2026-12-05T20:00:00Z", final=True)]}
                    if "dates=20261210" in url:
                        return {"events": [_mk_sb_ev("103", "2026-12-10T20:00:00Z", final=True)]}
                    if "dates=20261227" in url:
                        return {
                            "events": [
                                # Game 8101 tips at 19:00:00Z (DURING fetch!); Game 8102 tips at 19:05:00Z
                                _mk_sb_ev("8101", "2026-12-27T19:00:00Z", final=False),
                                _mk_sb_ev("8102", "2026-12-27T19:05:00Z", final=False),
                            ]
                        }
                    return {"events": []}

                post_fetch_ms = int(
                    round(parse_iso_utc_strict("2026-12-27T19:00:05Z").timestamp() * 1000)  # type: ignore[union-attr]
                )

                def post_fetch_clock() -> int:
                    # Assert clock is read ONLY AFTER team registry + schedule window fetches ran!
                    self.assertGreaterEqual(fetch_calls, 2)
                    return post_fetch_ms

                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)
                    live_dir = td / "live-state"
                    live_v3 = td / "live-v3.json"
                    live_rep = run_ncaa_live_schedule_prediction(
                        league,
                        target_start_date="2026-12-27",
                        target_end_date="2026-12-27",
                        season_start_date="2026-12-01",
                        state_dir=live_dir,
                        known_at_utc_ms=None,
                        monday_v3_out=live_v3,
                        fetch_fn=slow_espn_fetch,
                        clock_fn=post_fetch_clock,
                    )

                    # 19:00:00Z game MUST be skipped (`known_at_not_before_tipoff`), while 19:05:00Z is predicted!
                    self.assertEqual(live_rep["clock_mode"], CLOCK_MODE_LIVE_WALL)
                    self.assertFalse(live_rep["is_replay"])
                    self.assertEqual(live_rep["fetch_completed_at_utc_ms"], post_fetch_ms)
                    self.assertEqual(live_rep["known_at_utc"], "2026-12-27T19:00:05Z")
                    self.assertEqual(live_rep["predicted_game_count"], 1)
                    self.assertEqual(live_rep["skipped_game_count"], 1)
                    self.assertEqual(live_rep["predictions"][0]["espn_event_id"], "8102")
                    self.assertEqual(live_rep["predictions"][0]["clock_mode"], CLOCK_MODE_LIVE_WALL)
                    self.assertFalse(live_rep["predictions"][0]["is_replay"])
                    self.assertEqual(
                        live_rep["skipped_games"][0]["skip_reason"],
                        "known_at_not_before_tipoff",
                    )

                    live_frames = verify_and_load_snapshots(live_dir / "snapshots.jsonl")
                    self.assertEqual(live_frames[0]["clock_mode"], CLOCK_MODE_LIVE_WALL)
                    self.assertFalse(live_frames[0]["is_replay"])
                    live_v3_obj = json.loads(live_v3.read_text(encoding="utf-8"))
                    self.assertEqual(live_v3_obj["clock_mode"], CLOCK_MODE_LIVE_WALL)
                    self.assertFalse(live_v3_obj["is_replay"])
                    self.assertIs(live_v3_obj["ontology_write_blocked"], True)
                    self.assertNotIn("ordered_batches", live_v3_obj)
                    live_opps = live_v3_obj["research_tables"]["Opportunity"]
                    self.assertTrue(
                        all(o["properties"]["sourceSystem"].endswith(":live") for o in live_opps)
                    )

                    # Explicit `--known-at` replay stamps `explicit_replay_clock`, `is_replay=True`
                    replay_ms = int(
                        round(parse_iso_utc_strict("2026-12-27T18:55:00Z").timestamp() * 1000)  # type: ignore[union-attr]
                    )
                    replay_dir = td / "replay-state"
                    replay_v3 = td / "replay-v3.json"
                    replay_rep = run_ncaa_live_schedule_prediction(
                        league,
                        target_start_date="2026-12-27",
                        target_end_date="2026-12-27",
                        season_start_date="2026-12-01",
                        state_dir=replay_dir,
                        known_at_utc_ms=replay_ms,
                        monday_v3_out=replay_v3,
                        fetch_fn=slow_espn_fetch,
                        clock_fn=post_fetch_clock,
                    )
                    self.assertEqual(replay_rep["clock_mode"], CLOCK_MODE_EXPLICIT_REPLAY)
                    self.assertTrue(replay_rep["is_replay"])
                    self.assertIsNone(replay_rep["fetch_completed_at_utc_ms"])
                    self.assertEqual(replay_rep["predicted_game_count"], 2)
                    replay_v3_obj = json.loads(replay_v3.read_text(encoding="utf-8"))
                    self.assertEqual(replay_v3_obj["clock_mode"], CLOCK_MODE_EXPLICIT_REPLAY)
                    self.assertTrue(replay_v3_obj["is_replay"])
                    self.assertIs(replay_v3_obj["ontology_write_blocked"], True)
                    self.assertNotIn("ordered_batches", replay_v3_obj)
                    replay_opps = replay_v3_obj["research_tables"]["Opportunity"]
                    self.assertTrue(
                        all(o["properties"]["sourceSystem"].endswith(":replay") for o in replay_opps)
                    )

                    # Attempting to write replay into live_dir (or overwrite live_v3 with replay, or vice versa) MUST fail closed!
                    with self.assertRaises(ValueError):
                        run_ncaa_live_schedule_prediction(
                            league,
                            target_start_date="2026-12-27",
                            target_end_date="2026-12-27",
                            season_start_date="2026-12-01",
                            state_dir=live_dir,
                            known_at_utc_ms=replay_ms,
                            fetch_fn=slow_espn_fetch,
                            clock_fn=post_fetch_clock,
                        )
                    with self.assertRaises(ValueError):
                        run_ncaa_live_schedule_prediction(
                            league,
                            target_start_date="2026-12-27",
                            target_end_date="2026-12-27",
                            season_start_date="2026-12-01",
                            state_dir=td / "other-replay-dir",
                            known_at_utc_ms=replay_ms,
                            monday_v3_out=live_v3,
                            fetch_fn=slow_espn_fetch,
                            clock_fn=post_fetch_clock,
                        )

                    # Walk-forward backtest stamps `historical_walkforward_replay`, `is_replay=True`
                    bt_rep = run_ncaa_walkforward_backtest_and_backfill(
                        league,
                        season_start_date="2026-12-01",
                        eval_start_date="2026-12-10",
                        end_date="2026-12-10",
                        fetch_fn=slow_espn_fetch,
                    )
                    self.assertEqual(bt_rep["clock_mode"], CLOCK_MODE_WALKFORWARD_REPLAY)
                    self.assertTrue(bt_rep["is_replay"])


class TestRound4OfflineOutcomesIdentityRemediations(unittest.TestCase):
    """Covers offline --outcomes-json strict game_id, duplicate-slug anti-overwrite, unified team/league validation, and NBA backward compatibility."""

    def test_offline_outcomes_missing_blank_or_null_game_id_rejected_across_ncaam_and_ncaaw(
        self,
    ) -> None:
        from python.nba_backtest.ncaa import compute_ncaa_calibration_summary

        for league in ("NCAAM", "NCAAW"):
            for variant_label, gid_payload in (
                ("omitted", {}),
                ("empty_str", {"game_id": ""}),
                ("whitespace", {"game_id": "   \t  "}),
                ("null", {"game_id": None}),
            ):
                with self.subTest(league=league, variant=variant_label):
                    with tempfile.TemporaryDirectory() as td_raw:
                        td = Path(td_raw)
                        sdir, pred = TestRound3CoordinatorReviewRemediations._build_state_dir_for_league(
                            td,
                            league,
                            ev_id="7401",
                            sched_tipoff_utc="2026-12-10T20:00:00Z",
                            known_at_utc="2026-12-10T19:00:00Z",
                        )
                        slug = str(pred["poly_slug"])
                        tip_ms = int(pred["tipoff_utc_ms"])

                        row_dict: dict[str, Any] = {
                            "poly_slug": slug,
                            "date_iso": "2026-12-10",
                            "away_team": f"{league}:150",
                            "home_team": f"{league}:238",
                            "winner_team": f"{league}:150",
                            "away_score": 84,
                            "home_score": 76,
                            "espn_verified": True,
                            "status": "final",
                            "authoritative_tipoff_utc_ms": tip_ms,
                            **gid_payload,
                        }
                        outcomes_path = td / f"outcomes-{variant_label}.json"
                        outcomes_path.write_text(json.dumps([row_dict]), encoding="utf-8")

                        loaded = load_outcomes_json(outcomes_path)
                        self.assertIsNone(loaded[slug].game_id)

                        # 1) `cli.py settle --outcomes-json` rejects with `missing_outcome_game_id` & 0 scored
                        settle_out = td / "settle.json"
                        self.assertEqual(
                            cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(settle_out),
                                ]
                            ),
                            0,
                        )
                        settled = json.loads(settle_out.read_text(encoding="utf-8"))
                        self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 0)
                        self.assertEqual(
                            settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 0
                        )
                        self.assertEqual(
                            settled["forecast_metrics"]["models"]["zero_fit_elo_prob"]["n"], 0
                        )
                        self.assertEqual(len(settled["unresolved_outcome_issues"]), 1)
                        self.assertEqual(
                            settled["unresolved_outcome_issues"][0]["reason"],
                            "missing_outcome_game_id",
                        )

                        # 2) `cli.py backfill-ncaa --outcomes-json` rejects with `missing_outcome_game_id` & 0 scored
                        bf_out = td / "backfill.json"
                        self.assertEqual(
                            cli_main(
                                [
                                    "backfill-ncaa",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(bf_out),
                                ]
                            ),
                            0,
                        )
                        bf = json.loads(bf_out.read_text(encoding="utf-8"))
                        self.assertEqual(bf["reconciled_final_games"], 0)
                        self.assertEqual(
                            bf["settlement_forecast_metrics"]["settled_pregame_games"], 0
                        )
                        self.assertEqual(len(bf["unresolved_outcome_issues"]), 1)
                        self.assertEqual(
                            bf["unresolved_outcome_issues"][0]["reason"],
                            "missing_outcome_game_id",
                        )

                        # 3) Direct `compute_forecast_metrics` & `compute_ncaa_calibration_summary` also score 0
                        fm = compute_forecast_metrics({slug: pred}, loaded)
                        cal = compute_ncaa_calibration_summary({slug: pred}, loaded)
                        self.assertEqual(fm["settled_pregame_games"], 0)
                        self.assertEqual(fm["models"]["fair_prob_l2"]["n"], 0)
                        self.assertEqual(fm["models"]["zero_fit_elo_prob"]["n"], 0)
                        self.assertEqual(cal["reconciled_game_count"], 0)
                        self.assertEqual(cal["calibrated_model"]["n"], 0)
                        self.assertEqual(cal["zero_fit_elo_control"]["n"], 0)

    def test_offline_outcomes_team_league_and_game_id_mismatches_rejected_across_ncaam_and_ncaaw(
        self,
    ) -> None:
        from python.nba_backtest.ncaa import compute_ncaa_calibration_summary

        for league in ("NCAAM", "NCAAW"):
            other_league = "NCAAW" if league == "NCAAM" else "NCAAM"
            with tempfile.TemporaryDirectory() as td_raw:
                td = Path(td_raw)
                sdir, pred = TestRound3CoordinatorReviewRemediations._build_state_dir_for_league(
                    td,
                    league,
                    ev_id="7402",
                    sched_tipoff_utc="2026-12-10T20:00:00Z",
                    known_at_utc="2026-12-10T19:00:00Z",
                )
                slug = str(pred["poly_slug"])
                tip_ms = int(pred["tipoff_utc_ms"])

                cases = [
                    (
                        "wrong_event_gid",
                        {
                            "game_id": f"{league.lower()}:espn:9999",
                            "away_team": f"{league}:150",
                            "home_team": f"{league}:238",
                            "winner_team": f"{league}:150",
                        },
                        "outcome_game_id_mismatch",
                    ),
                    (
                        "cross_league_gid",
                        {
                            "game_id": f"{other_league.lower()}:espn:7402",
                            "away_team": f"{league}:150",
                            "home_team": f"{league}:238",
                            "winner_team": f"{league}:150",
                        },
                        "league_identity_mismatch",
                    ),
                    (
                        "cross_league_teams",
                        {
                            "game_id": f"{league.lower()}:espn:7402",
                            "away_team": f"{other_league}:150",
                            "home_team": f"{other_league}:238",
                            "winner_team": f"{other_league}:150",
                        },
                        "league_identity_mismatch",
                    ),
                    (
                        "mismatched_teams",
                        {
                            "game_id": f"{league.lower()}:espn:7402",
                            "away_team": f"{league}:999",
                            "home_team": f"{league}:238",
                            "winner_team": f"{league}:999",
                        },
                        "team_identity_mismatch",
                    ),
                ]

                for label, overrides, expected_reason in cases:
                    with self.subTest(league=league, case=label):
                        outcomes_path = td / f"outcomes-{label}.json"
                        outcomes_path.write_text(
                            json.dumps(
                                [
                                    {
                                        "poly_slug": slug,
                                        "date_iso": "2026-12-10",
                                        "away_score": 84,
                                        "home_score": 76,
                                        "espn_verified": True,
                                        "status": "final",
                                        "authoritative_tipoff_utc_ms": tip_ms,
                                        **overrides,
                                    }
                                ]
                            ),
                            encoding="utf-8",
                        )
                        loaded = load_outcomes_json(outcomes_path)
                        settle_out = td / f"settle-{label}.json"
                        bf_out = td / f"bf-{label}.json"
                        self.assertEqual(
                            cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(settle_out),
                                ]
                            ),
                            0,
                        )
                        self.assertEqual(
                            cli_main(
                                [
                                    "backfill-ncaa",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(outcomes_path),
                                    "--output-json",
                                    str(bf_out),
                                ]
                            ),
                            0,
                        )
                        settled = json.loads(settle_out.read_text(encoding="utf-8"))
                        bf = json.loads(bf_out.read_text(encoding="utf-8"))
                        self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 0)
                        self.assertEqual(
                            settled["forecast_metrics"]["models"]["fair_prob_l2"]["n"], 0
                        )
                        self.assertEqual(bf["reconciled_final_games"], 0)
                        self.assertEqual(
                            settled["unresolved_outcome_issues"][0]["reason"], expected_reason
                        )
                        self.assertEqual(
                            bf["unresolved_outcome_issues"][0]["reason"], expected_reason
                        )

                        fm = compute_forecast_metrics({slug: pred}, loaded)
                        cal = compute_ncaa_calibration_summary({slug: pred}, loaded)
                        self.assertEqual(fm["settled_pregame_games"], 0)
                        self.assertEqual(cal["reconciled_game_count"], 0)

    def test_load_outcomes_json_rejects_duplicate_slug_conflicts_and_non_string_game_id(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td_raw:
            td = Path(td_raw)

            # 1) Duplicate `poly_slug` in list with two different `game_id`s
            dup_diff_gid = td / "dup-diff-gid.json"
            dup_diff_gid.write_text(
                json.dumps(
                    [
                        {
                            "poly_slug": "ncaam-duke-van-2026-12-10-9001",
                            "date_iso": "2026-12-10",
                            "away_team": "NCAAM:150",
                            "home_team": "NCAAM:238",
                            "winner_team": "NCAAM:150",
                            "status": "final",
                            "authoritative_tipoff_utc_ms": 1_796_932_800_000,
                            "game_id": "ncaam:espn:9001",
                        },
                        {
                            "poly_slug": "ncaam-duke-van-2026-12-10-9001",
                            "date_iso": "2026-12-10",
                            "away_team": "NCAAM:150",
                            "home_team": "NCAAM:238",
                            "winner_team": "NCAAM:238",
                            "status": "final",
                            "authoritative_tipoff_utc_ms": 1_796_932_800_000,
                            "game_id": "ncaam:espn:9002",
                        },
                    ]
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "duplicate_outcome_slug_conflict"):
                load_outcomes_json(dup_diff_gid)

            # 2) Duplicate `poly_slug` where one entry has `game_id` and the other omits `game_id`
            dup_one_missing = td / "dup-one-missing.json"
            dup_one_missing.write_text(
                json.dumps(
                    [
                        {
                            "poly_slug": "ncaaw-duke-van-2026-12-10-9001",
                            "date_iso": "2026-12-10",
                            "away_team": "NCAAW:150",
                            "home_team": "NCAAW:238",
                            "winner_team": "NCAAW:150",
                            "status": "final",
                            "authoritative_tipoff_utc_ms": 1_796_932_800_000,
                            "game_id": "ncaaw:espn:9001",
                        },
                        {
                            "poly_slug": "ncaaw-duke-van-2026-12-10-9001",
                            "date_iso": "2026-12-10",
                            "away_team": "NCAAW:150",
                            "home_team": "NCAAW:238",
                            "winner_team": "NCAAW:150",
                            "status": "final",
                            "authoritative_tipoff_utc_ms": 1_796_932_800_000,
                        },
                    ]
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "duplicate_outcome_slug_conflict"):
                load_outcomes_json(dup_one_missing)

            # 3) Raw JSON object payload with duplicate object keys -> fail closed without silent overwrite!
            dup_json_obj = td / "dup-json-obj.json"
            dup_json_obj.write_text(
                '{"ncaam-duke-van-2026-12-10-9001": {"date_iso": "2026-12-10", "away_team": "NCAAM:150", "home_team": "NCAAM:238", "winner_team": "NCAAM:150", "game_id": "ncaam:espn:9001"}, '
                '"ncaam-duke-van-2026-12-10-9001": {"date_iso": "2026-12-10", "away_team": "NCAAM:150", "home_team": "NCAAM:238", "winner_team": "NCAAM:238", "game_id": "ncaam:espn:9002"}}',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "duplicate_outcome_slug_conflict"):
                load_outcomes_json(dup_json_obj)

            # 4) Non-string `game_id` (int or bool) -> fail closed with ValueError
            bad_gid_type = td / "bad-gid-type.json"
            bad_gid_type.write_text(
                json.dumps(
                    [
                        {
                            "poly_slug": "ncaam-duke-van-2026-12-10-9001",
                            "date_iso": "2026-12-10",
                            "away_team": "NCAAM:150",
                            "home_team": "NCAAM:238",
                            "winner_team": "NCAAM:150",
                            "game_id": 9001,
                        }
                    ]
                ),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                load_outcomes_json(bad_gid_type)

    def test_valid_offline_ncaa_outcomes_and_legacy_nba_outcomes_json_succeed_cleanly(
        self,
    ) -> None:
        from python.nba_backtest.spec import NbaBacktestSpec

        # 1) Positive offline `--outcomes-json` for BOTH NCAAM and NCAAW (`1/1` settled & reconciled)
        for league in ("NCAAM", "NCAAW"):
            with self.subTest(league=league):
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)
                    sdir, pred = TestRound3CoordinatorReviewRemediations._build_state_dir_for_league(
                        td,
                        league,
                        ev_id="7409",
                        sched_tipoff_utc="2026-12-10T20:00:00Z",
                        known_at_utc="2026-12-10T19:00:00Z",
                    )
                    slug = str(pred["poly_slug"])
                    tip_ms = int(pred["tipoff_utc_ms"])
                    outcomes_path = td / "valid-ncaa-outcomes.json"
                    outcomes_path.write_text(
                        json.dumps(
                            [
                                {
                                    "poly_slug": slug,
                                    "date_iso": "2026-12-10",
                                    "away_team": f"{league}:150",
                                    "home_team": f"{league}:238",
                                    "winner_team": f"{league}:150",
                                    "away_score": 84,
                                    "home_score": 76,
                                    "espn_verified": True,
                                    "status": "final",
                                    "authoritative_tipoff_utc_ms": tip_ms,
                                    "game_id": f"{league.lower()}:espn:7409",
                                }
                            ]
                        ),
                        encoding="utf-8",
                    )
                    settle_out = td / "settle-valid.json"
                    bf_out = td / "bf-valid.json"
                    self.assertEqual(
                        cli_main(
                            [
                                "settle",
                                "--state-dir",
                                str(sdir),
                                "--outcomes-json",
                                str(outcomes_path),
                                "--output-json",
                                str(settle_out),
                            ]
                        ),
                        0,
                    )
                    self.assertEqual(
                        cli_main(
                            [
                                "backfill-ncaa",
                                "--state-dir",
                                str(sdir),
                                "--outcomes-json",
                                str(outcomes_path),
                                "--output-json",
                                str(bf_out),
                            ]
                        ),
                        0,
                    )
                    settled = json.loads(settle_out.read_text(encoding="utf-8"))
                    bf = json.loads(bf_out.read_text(encoding="utf-8"))
                    self.assertEqual(settled["forecast_metrics"]["settled_pregame_games"], 1)
                    self.assertEqual(bf["reconciled_final_games"], 1)
                    self.assertEqual(settled["unresolved_outcome_issues"], [])
                    self.assertEqual(bf["unresolved_outcome_issues"], [])
                    self.assertEqual(
                        settled["forecast_metrics"]["models"]["fair_prob_l2"]["brier"],
                        bf["ncaa_calibration"]["calibrated_model"]["brier"],
                    )

        # 2) Legacy NBA `--outcomes-json` omitting `game_id` and `authoritative_tipoff_utc_ms`
        spec = NbaBacktestSpec()
        with tempfile.TemporaryDirectory() as td_raw:
            td = Path(td_raw)
            nba_dir = td / "nba-state"
            nba_dir.mkdir(parents=True, exist_ok=True)
            frame_body = {
                "captured_utc_ms": 1_797_800_000_000,
                "date_iso": "2026-12-20",
                "prev_frame_sha256": "0" * 64,
                "spec_sha256": spec.sha256(),
                "spec_version": spec.spec_version,
                "games": [
                    {
                        "date_iso": "2026-12-20",
                        "away_team": "LAL",
                        "home_team": "BOS",
                        "poly_slug": "nba-lal-bos-2026-12-20",
                        "clock_window": "pre_game_safe",
                        "away_report": {
                            "team": "LAL",
                            "poly_mid": 0.50,
                            "fair_prob_l2": 0.60,
                        },
                        "home_report": {
                            "team": "BOS",
                            "poly_mid": 0.50,
                            "fair_prob_l2": 0.40,
                        },
                    }
                ],
            }
            frame_sha = sha256_jcs_value(frame_body)
            (nba_dir / "snapshots.jsonl").write_text(
                canonical_jcs_string({**frame_body, "frame_sha256": frame_sha}) + "\n",
                encoding="utf-8",
            )
            write_json_canonical(
                nba_dir / "shadow_ledger.json",
                {
                    "last_applied_frame_sha256": frame_sha,
                    "open_maker_quotes": {},
                    "filled_positions": [
                        {
                            "quote_key": "nba-lal-bos-2026-12-20:LAL",
                            "poly_slug": "nba-lal-bos-2026-12-20",
                            "team": "LAL",
                            "token_id": "tok-lal",
                            "fill_mode": "maker_zero_fee_bid",
                            "entry_price": 0.50,
                            "fee_per_share": 0.0,
                            "notional_usd": 50.0,
                            "fair_prob_l2": 0.60,
                            "filled_utc_ms": 1_797_800_000_000,
                            "realized_pnl_usd": None,
                        }
                    ],
                    "canceled_quotes": [],
                },
            )
            nba_outcomes_path = td / "nba-outcomes.json"
            nba_outcomes_path.write_text(
                json.dumps(
                    [
                        {
                            "poly_slug": "nba-lal-bos-2026-12-20",
                            "date_iso": "2026-12-20",
                            "away_team": "LAL",
                            "home_team": "BOS",
                            "winner_team": "LAL",
                            "away_score": 112,
                            "home_score": 108,
                            "settled_utc_ms": 1_797_812_000_000,
                            "espn_verified": True,
                            "poly_verified": True,
                        }
                    ]
                ),
                encoding="utf-8",
            )
            nba_settle_out = td / "nba-settle.json"
            self.assertEqual(
                cli_main(
                    [
                        "settle",
                        "--state-dir",
                        str(nba_dir),
                        "--outcomes-json",
                        str(nba_outcomes_path),
                        "--output-json",
                        str(nba_settle_out),
                    ]
                ),
                0,
            )
            nba_rep = json.loads(nba_settle_out.read_text(encoding="utf-8"))
            self.assertEqual(nba_rep["settled_trade_count"], 1)
            self.assertAlmostEqual(nba_rep["total_realized_pnl_usd"], 50.0, places=4)
            self.assertEqual(nba_rep["forecast_metrics"]["settled_pregame_games"], 1)
            self.assertAlmostEqual(
                nba_rep["forecast_metrics"]["models"]["fair_prob_l2"]["brier"],
                0.16,
                places=6,
            )
            self.assertEqual(nba_rep["unresolved_outcome_issues"], [])


class TestPr1623CodexReviewRemediations(unittest.TestCase):
    """Dual-league (`NCAAM` & `NCAAW`) + NBA regression tests for PR #1623 Codex threads:
      - Thread 5060952595: Fail-closed `state_dir` ownership & `spec_version` guard with 0-byte mutation
      - Thread 5060952601: Exclude unverified live ESPN sportsbook odds in replay & backtest modes
      - Thread 5060952604: Canonical set-difference `unresolved_or_nonfinal_games` & per-game reasons
    """

    @staticmethod
    def _snapshot_dir_bytes(directory: Path) -> dict[str, tuple[bytes, str]]:
        import hashlib

        snap: dict[str, tuple[bytes, str]] = {}
        for entry in sorted(directory.rglob("*")):
            rel = str(entry.relative_to(directory))
            if entry.is_file():
                raw = entry.read_bytes()
                snap[rel] = (raw, hashlib.sha256(raw).hexdigest())
            else:
                snap[rel] = (b"<DIR>", "DIR")
        return snap

    @staticmethod
    def _make_sample_batch(league: str, *, date_iso: str = "2026-12-15") -> tuple[dict[str, Any], int]:
        hist = [
            _make_game(
                league,
                f"10{i}",
                f"2026-11-{10 + i:02d}",
                f"2026-11-{10 + i:02d}T23:00:00Z",
                "150",
                "DUKE",
                "238",
                "VAN",
                status="final",
                away_score=82,
                home_score=71,
            )
            for i in range(4)
        ]
        target = _make_game(
            league,
            "8001",
            date_iso,
            f"{date_iso}T23:00:00Z",
            "150",
            "DUKE",
            "238",
            "VAN",
            status="scheduled",
        )
        known_ms = int(parse_iso_utc_strict(f"{date_iso}T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
        batch = evaluate_ncaa_pregame_predictions(
            league,
            season_games=hist + [target],
            target_games=[target],
            known_at_utc_ms=known_ms,
        )
        return batch, known_ms

    def test_thread_5060952595_state_dir_ownership_guard_mutates_zero_bytes_on_rejection(
        self,
    ) -> None:
        nba_spec = NbaBacktestSpec()
        for league in ("NCAAM", "NCAAW"):
            other_league = "NCAAW" if league == "NCAAM" else "NCAAM"
            batch, known_ms = self._make_sample_batch(league)
            other_batch, other_known_ms = self._make_sample_batch(other_league)

            with self.subTest(league=league):
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)

                    # (a) Existing NBA state_dir lacking `league` and holding active positions/quotes
                    nba_dir = td / "nba-scanner-state"
                    nba_dir.mkdir(parents=True, exist_ok=True)
                    nba_frame_body = {
                        "captured_utc_ms": 1_797_000_000_000,
                        "date_iso": "2026-12-10",
                        "prev_frame_sha256": "0" * 64,
                        "spec_sha256": nba_spec.sha256(),
                        "spec_version": "monday.nba_cross_market.v1",
                        "games": [
                            {
                                "date_iso": "2026-12-10",
                                "away_team": "LAL",
                                "home_team": "BOS",
                                "poly_slug": "nba-lal-bos-2026-12-10",
                                "clock_window": "pre_game_safe",
                                "away_report": {"team": "LAL", "fair_prob_l2": 0.58},
                                "home_report": {"team": "BOS", "fair_prob_l2": 0.42},
                            }
                        ],
                    }
                    nba_fsha = sha256_jcs_value(nba_frame_body)
                    (nba_dir / "snapshots.jsonl").write_text(
                        canonical_jcs_string({**nba_frame_body, "frame_sha256": nba_fsha}) + "\n",
                        encoding="utf-8",
                    )
                    write_json_canonical(
                        nba_dir / "shadow_ledger.json",
                        {
                            "last_applied_frame_sha256": nba_fsha,
                            "open_maker_quotes": {
                                "nba-lal-bos-2026-12-10:LAL": {
                                    "quote_key": "nba-lal-bos-2026-12-10:LAL",
                                    "notional_usd": 40.0,
                                }
                            },
                            "filled_positions": [
                                {
                                    "quote_key": "nba-lal-bos-2026-12-10:LAL",
                                    "poly_slug": "nba-lal-bos-2026-12-10",
                                    "team": "LAL",
                                    "entry_price": 0.50,
                                    "fee_per_share": 0.0,
                                    "notional_usd": 50.0,
                                }
                            ],
                            "canceled_quotes": [
                                {
                                    "quote_key": "nba-lal-bos-2026-12-10:BOS",
                                    "reason": "tipoff_freeze",
                                    "canceled_utc_ms": 1_797_000_010_000,
                                }
                            ],
                        },
                    )
                    nba_before = self._snapshot_dir_bytes(nba_dir)
                    with self.assertRaises(ValueError):
                        persist_ncaa_prediction_state_dir(
                            nba_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                        )
                    self.assertEqual(self._snapshot_dir_bytes(nba_dir), nba_before)
                    self.assertFalse((nba_dir / "predictions.json").exists())

                    # Also verify runner entrypoint rejects NBA dir BEFORE network calls or writes
                    def fail_if_fetched(_url: str) -> Any:
                        raise AssertionError("Runner should reject foreign state_dir before HTTP fetch")

                    with self.assertRaises(ValueError):
                        run_ncaa_live_schedule_prediction(
                            league,
                            target_start_date="2026-12-15",
                            target_end_date="2026-12-15",
                            season_start_date="2026-11-05",
                            state_dir=nba_dir,
                            known_at_utc_ms=known_ms,
                            fetch_fn=fail_if_fetched,
                        )
                    self.assertEqual(self._snapshot_dir_bytes(nba_dir), nba_before)

                    # (b) Existing NCAA-labeled `shadow_ledger.json` with non-empty positions / quotes / cancels
                    for ledger_case, bad_field in (
                        ("filled_positions", {"filled_positions": [{"quote_key": "q1", "notional_usd": 10.0}]}),
                        ("open_maker_quotes", {"open_maker_quotes": {"q1": {"notional_usd": 10.0}}}),
                        ("canceled_quotes", {"canceled_quotes": [{"quote_key": "q0", "reason": "cancel"}]}),
                        ("malformed_quotes_type", {"open_maker_quotes": ["not-a-dict"]}),
                    ):
                        case_dir = td / f"ledger-{ledger_case}"
                        persist_ncaa_prediction_state_dir(
                            case_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                        )
                        ledger_obj = json.loads(
                            (case_dir / "shadow_ledger.json").read_text(encoding="utf-8")
                        )
                        ledger_obj.update(bad_field)
                        write_json_canonical(case_dir / "shadow_ledger.json", ledger_obj)
                        case_before = self._snapshot_dir_bytes(case_dir)
                        batch_next, next_ms = self._make_sample_batch(league, date_iso="2026-12-16")
                        with self.assertRaises(ValueError):
                            persist_ncaa_prediction_state_dir(
                                case_dir, batch_next, captured_utc_ms=next_ms, date_iso="2026-12-16"
                            )
                        self.assertEqual(self._snapshot_dir_bytes(case_dir), case_before)

                    # (c) Cross-gender `NCAAM` vs `NCAAW` directory rejection with 0-byte mutation
                    cross_dir = td / "cross-gender-dir"
                    persist_ncaa_prediction_state_dir(
                        cross_dir, other_batch, captured_utc_ms=other_known_ms, date_iso="2026-12-15"
                    )
                    cross_before = self._snapshot_dir_bytes(cross_dir)
                    with self.assertRaises(ValueError):
                        persist_ncaa_prediction_state_dir(
                            cross_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                        )
                    self.assertEqual(self._snapshot_dir_bytes(cross_dir), cross_before)

                    # (d1) Orphan `shadow_ledger.json` without `snapshots.jsonl`
                    orphan_dir = td / "orphan-ledger-dir"
                    orphan_dir.mkdir(parents=True, exist_ok=True)
                    write_json_canonical(
                        orphan_dir / "shadow_ledger.json",
                        {
                            "last_applied_frame_sha256": "a" * 64,
                            "open_maker_quotes": {},
                            "filled_positions": [{"quote_key": "q1", "notional_usd": 50.0}],
                            "canceled_quotes": [],
                        },
                    )
                    orphan_before = self._snapshot_dir_bytes(orphan_dir)
                    with self.assertRaises(ValueError):
                        persist_ncaa_prediction_state_dir(
                            orphan_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                        )
                    self.assertEqual(self._snapshot_dir_bytes(orphan_dir), orphan_before)

                    # (d2) Mixed/unknown file in `state_dir`
                    mixed_dir = td / "mixed-unknown-dir"
                    persist_ncaa_prediction_state_dir(
                        mixed_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                    )
                    (mixed_dir / "foreign_state.json").write_text('{"nba": true}\n', encoding="utf-8")
                    mixed_before = self._snapshot_dir_bytes(mixed_dir)
                    batch_next2, next_ms2 = self._make_sample_batch(league, date_iso="2026-12-16")
                    with self.assertRaises(ValueError):
                        persist_ncaa_prediction_state_dir(
                            mixed_dir, batch_next2, captured_utc_ms=next_ms2, date_iso="2026-12-16"
                        )
                    self.assertEqual(self._snapshot_dir_bytes(mixed_dir), mixed_before)

                    # (d3) Snapshot frame carrying `league` but non-NCAA `spec_version`
                    bad_spec_dir = td / "bad-spec-version-dir"
                    bad_spec_dir.mkdir(parents=True, exist_ok=True)
                    forged_body = {
                        "captured_utc_ms": 1_797_000_000_000,
                        "date_iso": "2026-12-10",
                        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
                        "games": [],
                        "league": league,
                        "prev_frame_sha256": "0" * 64,
                        "spec_sha256": nba_spec.sha256(),
                        "spec_version": "monday.nba_cross_market.v1",
                    }
                    forged_sha = sha256_jcs_value(forged_body)
                    (bad_spec_dir / "snapshots.jsonl").write_text(
                        canonical_jcs_string({**forged_body, "frame_sha256": forged_sha}) + "\n",
                        encoding="utf-8",
                    )
                    bad_spec_before = self._snapshot_dir_bytes(bad_spec_dir)
                    with self.assertRaises(ValueError):
                        persist_ncaa_prediction_state_dir(
                            bad_spec_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                        )
                    self.assertEqual(self._snapshot_dir_bytes(bad_spec_dir), bad_spec_before)

                    # (e) Positive control: clean NCAA dir stamps `league` & `spec_version` and allows valid append
                    valid_dir = td / "valid-ncaa-dir"
                    r1 = persist_ncaa_prediction_state_dir(
                        valid_dir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                    )
                    self.assertFalse(r1["idempotent_reused"])
                    saved_ledger = json.loads(
                        (valid_dir / "shadow_ledger.json").read_text(encoding="utf-8")
                    )
                    self.assertEqual(saved_ledger["league"], league)
                    self.assertEqual(
                        saved_ledger["spec_version"], get_ncaa_league_spec(league).spec_version
                    )
                    r2 = persist_ncaa_prediction_state_dir(
                        valid_dir, batch_next2, captured_utc_ms=next_ms2, date_iso="2026-12-16"
                    )
                    self.assertEqual(r2["frame_count"], 2)

    def test_thread_5060952601_replay_and_backtest_strip_unverified_sportsbook_odds_while_live_retains(
        self,
    ) -> None:
        for league in ("NCAAM", "NCAAW"):
            spec = get_ncaa_league_spec(league)
            slug_sport = spec.espn_sport_slug

            def make_espn_router() -> Any:
                def router(url: str) -> dict[str, Any]:
                    if f"/{slug_sport}/teams" in url:
                        return {
                            "sports": [
                                {
                                    "leagues": [
                                        {
                                            "teams": [
                                                {
                                                    "team": {
                                                        "id": "150",
                                                        "abbreviation": "DUKE",
                                                        "displayName": "Duke",
                                                    }
                                                },
                                                {
                                                    "team": {
                                                        "id": "238",
                                                        "abbreviation": "VAN",
                                                        "displayName": "Vanderbilt",
                                                    }
                                                },
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    for idx in range(4):
                        day = f"2026111{idx}"
                        if f"dates={day}" in url:
                            return {
                                "events": [
                                    {
                                        "id": f"820{idx}",
                                        "date": f"2026-11-1{idx}T23:00Z",
                                        "season": {"year": 2027, "type": 2},
                                        "competitions": [
                                            {
                                                "id": f"820{idx}",
                                                "date": f"2026-11-1{idx}T23:00Z",
                                                "timeValid": True,
                                                "neutralSite": False,
                                                "status": {
                                                    "period": spec.regulation_periods,
                                                    "type": {
                                                        "name": "STATUS_FINAL",
                                                        "state": "post",
                                                        "completed": True,
                                                    },
                                                },
                                                "competitors": [
                                                    {
                                                        "homeAway": "away",
                                                        "score": "81",
                                                        "team": {"id": "150", "abbreviation": "DUKE"},
                                                    },
                                                    {
                                                        "homeAway": "home",
                                                        "score": "72",
                                                        "team": {"id": "238", "abbreviation": "VAN"},
                                                    },
                                                ],
                                            }
                                        ],
                                    }
                                ]
                            }
                    if "dates=20261215" in url:
                        return {
                            "events": [
                                {
                                    "id": "8299",
                                    "date": "2026-12-15T23:00Z",
                                    "season": {"year": 2027, "type": 2},
                                    "competitions": [
                                        {
                                            "id": "8299",
                                            "date": "2026-12-15T23:00Z",
                                            "timeValid": True,
                                            "neutralSite": False,
                                            "status": {
                                                "period": 0,
                                                "type": {
                                                    "name": "STATUS_SCHEDULED",
                                                    "state": "pre",
                                                    "completed": False,
                                                },
                                            },
                                            "odds": [
                                                {
                                                    "awayTeamOdds": {"moneyLine": -180},
                                                    "homeTeamOdds": {"moneyLine": 150},
                                                }
                                            ],
                                            "competitors": [
                                                {
                                                    "homeAway": "away",
                                                    "team": {"id": "150", "abbreviation": "DUKE"},
                                                },
                                                {
                                                    "homeAway": "home",
                                                    "team": {"id": "238", "abbreviation": "VAN"},
                                                },
                                            ],
                                        }
                                    ],
                                }
                            ]
                        }
                    return {"events": []}

                return router

            past_known_ms = int(parse_iso_utc_strict("2026-12-15T12:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
            live_clock_ms = int(parse_iso_utc_strict("2026-12-15T18:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
            tipoff_ms = int(parse_iso_utc_strict("2026-12-15T23:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]

            with self.subTest(league=league):
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)

                    # 1) `explicit_replay_clock` (`predict-ncaa --known-at`) strips un-timestamped ESPN odds
                    replay_dir = td / "replay-dir"
                    replay_rep = run_ncaa_live_schedule_prediction(
                        league,
                        target_start_date="2026-12-15",
                        target_end_date="2026-12-15",
                        season_start_date="2026-11-09",
                        state_dir=replay_dir,
                        known_at_utc_ms=past_known_ms,
                        fetch_fn=make_espn_router(),
                        clock_fn=lambda: live_clock_ms,
                    )
                    self.assertEqual(replay_rep["clock_mode"], "explicit_replay_clock")
                    self.assertTrue(replay_rep["is_replay"])
                    replay_pred = replay_rep["predictions"][0]
                    self.assertIsNone(replay_pred["away_report"]["sportsbook_prob"])
                    self.assertIsNone(replay_pred["home_report"]["sportsbook_prob"])

                    final_out = {
                        replay_pred["poly_slug"]: GameOutcome(
                            poly_slug=replay_pred["poly_slug"],
                            date_iso="2026-12-15",
                            away_team=f"{league}:150",
                            home_team=f"{league}:238",
                            winner_team=f"{league}:150",
                            away_score=80,
                            home_score=70,
                            espn_verified=True,
                            status="final",
                            authoritative_tipoff_utc_ms=tipoff_ms,
                            game_id=f"{league.lower()}:espn:8299",
                        )
                    }
                    settled_replay = settle_shadow_state_dir(replay_dir, outcomes=final_out)
                    self.assertEqual(settled_replay["forecast_metrics"]["settled_pregame_games"], 1)
                    self.assertEqual(
                        settled_replay["forecast_metrics"]["models"]["sportsbook_prob"]["n"], 0
                    )
                    self.assertIsNone(
                        settled_replay["forecast_metrics"]["models"]["sportsbook_prob"]["brier"]
                    )

                    # 2) `backtest-ncaa` (`historical_walkforward_replay`) on a scheduled game also strips odds
                    bt_dir = td / "bt-dir"
                    bt_rep = run_ncaa_walkforward_backtest_and_backfill(
                        league,
                        season_start_date="2026-11-09",
                        eval_start_date="2026-12-15",
                        end_date="2026-12-15",
                        state_dir=bt_dir,
                        fetch_fn=make_espn_router(),
                    )
                    self.assertEqual(bt_rep["predicted_game_count"], 1)
                    bt_frames = verify_and_load_snapshots(bt_dir / "snapshots.jsonl")
                    bt_game = bt_frames[-1]["games"][0]
                    self.assertIsNone(bt_game["away_report"]["sportsbook_prob"])
                    self.assertIsNone(bt_game["home_report"]["sportsbook_prob"])
                    settled_bt = settle_shadow_state_dir(bt_dir, outcomes=final_out)
                    self.assertEqual(
                        settled_bt["forecast_metrics"]["models"]["sportsbook_prob"]["n"], 0
                    )

                    # 3) Defensive scoring guard: forged `sportsbook_prob` on replay row without verified
                    # `odds_quoted_at_utc_ms <= known_at_utc_ms` is NEVER scored by `compute_forecast_metrics`!
                    forged_unverified = {
                        **replay_pred,
                        "away_report": {**replay_pred["away_report"], "sportsbook_prob": 0.62},
                    }
                    fm_unverified = compute_forecast_metrics(
                        {replay_pred["poly_slug"]: forged_unverified}, final_out
                    )
                    self.assertEqual(fm_unverified["settled_pregame_games"], 1)
                    self.assertEqual(fm_unverified["models"]["sportsbook_prob"]["n"], 0)

                    forged_post_known_quote = {
                        **replay_pred,
                        "away_report": {
                            **replay_pred["away_report"],
                            "sportsbook_prob": 0.62,
                            "odds_quoted_at_utc_ms": past_known_ms + 60_000,
                        },
                    }
                    fm_post_quote = compute_forecast_metrics(
                        {replay_pred["poly_slug"]: forged_post_known_quote}, final_out
                    )
                    self.assertEqual(fm_post_quote["models"]["sportsbook_prob"]["n"], 0)

                    # 4) Positive control: `live_wall_clock` (`predict-ncaa` without `--known-at`) retains & scores pre-game odds!
                    live_dir = td / "live-dir"
                    live_rep = run_ncaa_live_schedule_prediction(
                        league,
                        target_start_date="2026-12-15",
                        target_end_date="2026-12-15",
                        season_start_date="2026-11-09",
                        state_dir=live_dir,
                        known_at_utc_ms=None,
                        fetch_fn=make_espn_router(),
                        clock_fn=lambda: live_clock_ms,
                    )
                    self.assertEqual(live_rep["clock_mode"], "live_wall_clock")
                    self.assertFalse(live_rep["is_replay"])
                    live_pred = live_rep["predictions"][0]
                    self.assertIsNotNone(live_pred["away_report"]["sportsbook_prob"])
                    self.assertIsNotNone(live_pred["home_report"]["sportsbook_prob"])
                    self.assertAlmostEqual(
                        live_pred["away_report"]["sportsbook_prob"]
                        + live_pred["home_report"]["sportsbook_prob"],
                        1.0,
                        places=5,
                    )
                    settled_live = settle_shadow_state_dir(live_dir, outcomes=final_out)
                    self.assertEqual(
                        settled_live["forecast_metrics"]["models"]["sportsbook_prob"]["n"], 1
                    )
                    self.assertIsNotNone(
                        settled_live["forecast_metrics"]["models"]["sportsbook_prob"]["brier"]
                    )

    def test_thread_5060952604_set_difference_unresolved_count_and_per_game_reasons(
        self,
    ) -> None:
        for league in ("NCAAM", "NCAAW"):
            hist = [
                _make_game(
                    league,
                    f"10{i}",
                    f"2026-11-{10 + i:02d}",
                    f"2026-11-{10 + i:02d}T23:00:00Z",
                    "150",
                    "DUKE",
                    "238",
                    "VAN",
                    status="final",
                    away_score=82,
                    home_score=71,
                )
                for i in range(4)
            ] + [
                _make_game(
                    league,
                    f"20{i}",
                    f"2026-11-{10 + i:02d}",
                    f"2026-11-{10 + i:02d}T21:00:00Z",
                    "96",
                    "UK",
                    "99",
                    "LSU",
                    status="final",
                    away_score=77,
                    home_score=69,
                )
                for i in range(4)
            ]
            g1 = _make_game(
                league,
                "8301",
                "2026-12-15",
                "2026-12-15T22:00:00Z",
                "150",
                "DUKE",
                "238",
                "VAN",
                status="scheduled",
            )
            g2 = _make_game(
                league,
                "8302",
                "2026-12-15",
                "2026-12-15T23:30:00Z",
                "96",
                "UK",
                "99",
                "LSU",
                status="scheduled",
            )
            known_ms = int(parse_iso_utc_strict("2026-12-15T17:00:00Z").timestamp() * 1000)  # type: ignore[union-attr]
            batch = evaluate_ncaa_pregame_predictions(
                league,
                season_games=hist + [g1, g2],
                target_games=[g1, g2],
                known_at_utc_ms=known_ms,
            )
            self.assertEqual(batch["predicted_game_count"], 2)
            p1, p2 = batch["predictions"][0], batch["predictions"][1]

            with self.subTest(league=league):
                with tempfile.TemporaryDirectory() as td_raw:
                    td = Path(td_raw)
                    sdir = td / "two-game-state"
                    persist_ncaa_prediction_state_dir(
                        sdir, batch, captured_utc_ms=known_ms, date_iso="2026-12-15"
                    )

                    def run_cli_pair(label: str, payload: Any) -> tuple[dict[str, Any], dict[str, Any]]:
                        out_file = td / f"outcomes-{label}.json"
                        out_file.write_text(json.dumps(payload), encoding="utf-8")
                        settle_file = td / f"settle-{label}.json"
                        bf_file = td / f"bf-{label}.json"
                        self.assertEqual(
                            cli_main(
                                [
                                    "settle",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(out_file),
                                    "--output-json",
                                    str(settle_file),
                                ]
                            ),
                            0,
                        )
                        self.assertEqual(
                            cli_main(
                                [
                                    "backfill-ncaa",
                                    "--state-dir",
                                    str(sdir),
                                    "--outcomes-json",
                                    str(out_file),
                                    "--output-json",
                                    str(bf_file),
                                ]
                            ),
                            0,
                        )
                        return (
                            json.loads(settle_file.read_text(encoding="utf-8")),
                            json.loads(bf_file.read_text(encoding="utf-8")),
                        )

                    # (a) Empty outcomes (`[]` and `{}`)
                    for empty_label, empty_payload in (("empty_list", []), ("empty_map", {})):
                        settled_e, bf_e = run_cli_pair(empty_label, empty_payload)
                        self.assertEqual(bf_e["predicted_pregame_games"], 2)
                        self.assertEqual(bf_e["reconciled_final_games"], 0)
                        self.assertEqual(bf_e["unresolved_or_nonfinal_games"], 2)
                        self.assertEqual(
                            bf_e["reconciled_final_games"] + bf_e["unresolved_or_nonfinal_games"],
                            bf_e["predicted_pregame_games"],
                        )
                        self.assertEqual(settled_e["forecast_metrics"]["settled_pregame_games"], 0)
                        self.assertEqual(len(bf_e["unresolved_outcome_issues"]), 2)
                        self.assertEqual(len(settled_e["unresolved_outcome_issues"]), 2)
                        self.assertEqual(
                            {i["game_id"]: i["reason"] for i in bf_e["unresolved_outcome_issues"]},
                            {
                                p1["game_id"]: "missing_offline_outcome",
                                p2["game_id"]: "missing_offline_outcome",
                            },
                        )

                    # (b) Missing predicted games (outcomes file only has unrelated game 8999)
                    settled_m, bf_m = run_cli_pair(
                        "unrelated_only",
                        [
                            {
                                "poly_slug": f"{league.lower()}-unc-uva-2026-12-15-8999",
                                "game_id": f"{league.lower()}:espn:8999",
                                "date_iso": "2026-12-15",
                                "away_team": f"{league}:153",
                                "home_team": f"{league}:258",
                                "winner_team": f"{league}:153",
                                "status": "final",
                                "authoritative_tipoff_utc_ms": int(p1["tipoff_utc_ms"]),
                            }
                        ],
                    )
                    self.assertEqual(bf_m["reconciled_final_games"], 0)
                    self.assertEqual(bf_m["unresolved_or_nonfinal_games"], 2)
                    self.assertEqual(len(bf_m["unresolved_outcome_issues"]), 2)
                    self.assertEqual(
                        {i["game_id"]: i["reason"] for i in settled_m["unresolved_outcome_issues"]},
                        {
                            p1["game_id"]: "missing_offline_outcome",
                            p2["game_id"]: "missing_offline_outcome",
                        },
                    )

                    # (c) Partial 1-of-2 outcomes (`p1` final, `p2` missing)
                    p1_final_obj = {
                        "poly_slug": p1["poly_slug"],
                        "game_id": p1["game_id"],
                        "date_iso": "2026-12-15",
                        "away_team": p1["away_team"],
                        "home_team": p1["home_team"],
                        "winner_team": p1["away_team"],
                        "away_score": 85,
                        "home_score": 74,
                        "status": "final",
                        "authoritative_tipoff_utc_ms": int(p1["tipoff_utc_ms"]),
                    }
                    settled_p, bf_p = run_cli_pair("partial_1_of_2", [p1_final_obj])
                    self.assertEqual(bf_p["predicted_pregame_games"], 2)
                    self.assertEqual(bf_p["reconciled_final_games"], 1)
                    self.assertEqual(bf_p["unresolved_or_nonfinal_games"], 1)
                    self.assertEqual(
                        bf_p["reconciled_final_games"] + bf_p["unresolved_or_nonfinal_games"],
                        bf_p["predicted_pregame_games"],
                    )
                    self.assertEqual(settled_p["forecast_metrics"]["settled_pregame_games"], 1)
                    self.assertEqual(len(bf_p["unresolved_outcome_issues"]), 1)
                    self.assertEqual(bf_p["unresolved_outcome_issues"][0]["game_id"], p2["game_id"])
                    self.assertEqual(
                        bf_p["unresolved_outcome_issues"][0]["reason"], "missing_offline_outcome"
                    )

                    # (d) Non-final statuses (`postponed`, `in_progress`, `cancelled`, `scheduled`, with null winner/tipoff)
                    for st_a, st_b in (
                        ("postponed", "in_progress"),
                        ("cancelled", "scheduled"),
                    ):
                        settled_nf, bf_nf = run_cli_pair(
                            f"nonfinal-{st_a}-{st_b}",
                            [
                                {
                                    "poly_slug": p1["poly_slug"],
                                    "game_id": p1["game_id"],
                                    "date_iso": "2026-12-15",
                                    "away_team": p1["away_team"],
                                    "home_team": p1["home_team"],
                                    "winner_team": None,
                                    "status": st_a,
                                    "authoritative_tipoff_utc_ms": None,
                                },
                                {
                                    "poly_slug": p2["poly_slug"],
                                    "game_id": p2["game_id"],
                                    "date_iso": "2026-12-15",
                                    "away_team": p2["away_team"],
                                    "home_team": p2["home_team"],
                                    "status": st_b,
                                },
                            ],
                        )
                        self.assertEqual(bf_nf["reconciled_final_games"], 0)
                        self.assertEqual(bf_nf["unresolved_or_nonfinal_games"], 2)
                        self.assertEqual(
                            bf_nf["reconciled_final_games"] + bf_nf["unresolved_or_nonfinal_games"],
                            bf_nf["predicted_pregame_games"],
                        )
                        self.assertEqual(settled_nf["forecast_metrics"]["settled_pregame_games"], 0)
                        by_gid = {i["game_id"]: i for i in bf_nf["unresolved_outcome_issues"]}
                        self.assertEqual(by_gid[p1["game_id"]]["reason"], "outcome_not_final")
                        self.assertEqual(by_gid[p1["game_id"]]["outcome_status"], st_a)
                        self.assertEqual(by_gid[p2["game_id"]]["reason"], "outcome_not_final")
                        self.assertEqual(by_gid[p2["game_id"]]["outcome_status"], st_b)

                    # (e) Mixed 1 final + 1 postponed -> 1 reconciled + 1 unresolved (`outcome_not_final`) == 2
                    settled_mix, bf_mix = run_cli_pair(
                        "mixed_final_postponed",
                        [
                            p1_final_obj,
                            {
                                "poly_slug": p2["poly_slug"],
                                "game_id": p2["game_id"],
                                "date_iso": "2026-12-15",
                                "away_team": p2["away_team"],
                                "home_team": p2["home_team"],
                                "winner_team": None,
                                "status": "postponed",
                            },
                        ],
                    )
                    self.assertEqual(bf_mix["reconciled_final_games"], 1)
                    self.assertEqual(bf_mix["unresolved_or_nonfinal_games"], 1)
                    self.assertEqual(settled_mix["forecast_metrics"]["settled_pregame_games"], 1)
                    self.assertEqual(len(bf_mix["unresolved_outcome_issues"]), 1)
                    self.assertEqual(
                        bf_mix["unresolved_outcome_issues"][0],
                        {
                            "poly_slug": p2["poly_slug"],
                            "game_id": p2["game_id"],
                            "outcome_game_id": p2["game_id"],
                            "outcome_status": "postponed",
                            "reason": "outcome_not_final",
                        },
                    )


if __name__ == "__main__":
    unittest.main()
