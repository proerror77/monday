"""Offline-deterministic unit and regression tests for NCAA D1 (`NCAAM` / `NCAAW`) predictions."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from python.nba_backtest.cli import main as cli_main
from python.nba_backtest.ncaa import (
    FORBIDDEN_LIVE_SHADOW_SOURCES,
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
    backfill_ncaa_outcomes_for_state_dir,
    build_ncaa_monday_v3_projection,
    compute_ncaa_elo_win_prob,
    deduplicate_ncaa_games,
    evaluate_ncaa_pregame_predictions,
    make_canonical_ncaa_event_slug,
    make_canonical_ncaa_game_id,
    make_canonical_ncaa_team_id,
    parse_espn_ncaa_scoreboard_event,
    parse_espn_ncaa_teams_payload,
    parse_iso_utc_strict,
    persist_ncaa_prediction_state_dir,
    update_ncaa_mov_elo,
)
from python.nba_backtest.settlement import (
    extract_games_meta_from_state_dir,
    resolve_live_outcomes_for_games,
    settle_shadow_state_dir,
    verify_and_load_snapshots,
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

            # Verify MondayV3 read-only Ontology projection airgap & schema keys
            proj = build_ncaa_monday_v3_projection(frames[0], now_utc_ms=known_ms)
            self.assertEqual(proj["schema_version"], NCAA_MONDAY_V3_PROJECTION_SCHEMA)
            self.assertFalse(proj["executable"])
            sources = {b["source"] for b in proj["ordered_batches"]}
            self.assertTrue(sources.isdisjoint(FORBIDDEN_LIVE_SHADOW_SOURCES))
            opps = next(b["rows"] for b in proj["ordered_batches"] if b["source"] == "OpportunitySource")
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
            )
        }
        cal = compute_ncaa_calibration_summary(latest, outcomes)
        self.assertEqual(cal["calibrated_model"]["n"], 1)
        self.assertEqual(cal["zero_fit_elo_control"]["n"], 1)
        fm = compute_forecast_metrics(latest, outcomes)
        self.assertEqual(fm["models"]["fair_prob_l2"]["n"], 1)
        self.assertEqual(fm["models"]["zero_fit_elo_prob"]["n"], 1)


if __name__ == "__main__":
    unittest.main()
