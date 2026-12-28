"""Unit tests for strict-PIT non-garbage-time NBA Q4 Surge study and L2 Shadow replay."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from python.nba_backtest.long_gamma_study import NBA_L2_TAPE_SCHEMA
from python.nba_backtest.q4_surge_study import (
    Q4_SURGE_L2_REPLAY_SCHEMA,
    Q4_SURGE_PROFILE_SCHEMA,
    Q4_SURGE_STUDY_SCHEMA,
    Q4L2ReplaySpec,
    Q4SurgeSpec,
    compute_strict_pit_q4_surge_history,
    evaluate_q4_surge_dataset,
    replay_l2_tape_q4_surge,
    replay_l2_tape_q4_surge_file,
    run_q4_surge_study_file,
    stern_market_q3_home_win_prob,
)
from python.nba_backtest.spec import EXECUTION_MODE, sha256_jcs_value


def _make_book(bid: float, ask: float, size: float = 50.0) -> dict[str, Any]:
    return {
        "best_bid": bid,
        "best_ask": ask,
        "mid_price": round(0.5 * (bid + ask), 4),
        "crossed": False,
        "spread_bps": round((ask - bid) * 10_000.0, 1),
        "bids": [{"price": bid, "size_shares": size}],
        "asks": [{"price": ask, "size_shares": size}],
    }


def _write_chained_tape(path: Path, raw_frames: list[dict[str, Any]]) -> None:
    prev = "0" * 64
    lines: list[str] = []
    for f in raw_frames:
        body = {
            "schema_version": NBA_L2_TAPE_SCHEMA,
            "execution_mode": EXECUTION_MODE,
            "date_iso": "2026-12-26",
            "prev_frame_sha256": prev,
            **f,
        }
        digest = sha256_jcs_value(body)
        rec = {**body, "frame_sha256": digest}
        prev = digest
        lines.append(json.dumps(rec, sort_keys=True))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


class TestQ4SurgeStudy(unittest.TestCase):
    def test_garbage_time_excluded_from_close_q4_and_day_batch_pit(self) -> None:
        games = [
            # Blowout (+20 after Q3): UTA wins Q4 by +12 in garbage time -> must NOT affect CloseQ4
            {
                "event_id": "1",
                "date": "20261101",
                "season": "2026-2027",
                "home": "UTA",
                "away": "BOS",
                "q3_home_margin": -20,
                "q4_home_net": 12,
                "final_home_win": 0,
                "closing_spread_abs": 7.5,
                "fav_is_home": False,
                "q3_end_home_wp": 0.05,
                "q4_home_min": 0.01,
                "q4_home_max": 0.10,
                "players": {"home": [], "away": []},
            },
            # Same-day game: UTA must still see 0 prior games (day-batch PIT)
            {
                "event_id": "2",
                "date": "20261101",
                "season": "2026-2027",
                "home": "UTA",
                "away": "MIA",
                "q3_home_margin": -2,
                "q4_home_net": -6,
                "final_home_win": 0,
                "closing_spread_abs": 2.0,
                "fav_is_home": False,
                "q3_end_home_wp": 0.42,
                "q4_home_min": 0.0,
                "q4_home_max": 0.50,
                "players": {"home": [], "away": []},
            },
            # Next day: UTA has 1 garbage Q4 (+12) and 1 close Q4 (-6); CloseQ4 must be negative
            {
                "event_id": "3",
                "date": "20261102",
                "season": "2026-2027",
                "home": "UTA",
                "away": "ORL",
                "q3_home_margin": 0,
                "q4_home_net": -4,
                "final_home_win": 0,
                "closing_spread_abs": 1.0,
                "fav_is_home": True,
                "q3_end_home_wp": 0.52,
                "q4_home_min": 0.0,
                "q4_home_max": 0.55,
                "players": {"home": [], "away": []},
            },
        ]
        enriched, profiles = compute_strict_pit_q4_surge_history(games)
        # Same-day isolation
        self.assertEqual(enriched[1]["pit"]["home_team"]["games_played"], 0)
        # Next day: garbage time separated from CloseQ4
        day2_uta = enriched[2]["pit"]["home_team"]
        self.assertEqual(day2_uta["close_q4_games"], 1)
        self.assertEqual(day2_uta["garbage_q4_games"], 1)
        self.assertAlmostEqual(day2_uta["close_q4_net"], -6.0)
        self.assertAlmostEqual(day2_uta["garbage_q4_net"], 12.0)
        self.assertLess(day2_uta["close_q4_shrunk"], 0.0)
        self.assertEqual(profiles["schema_version"], Q4_SURGE_PROFILE_SCHEMA)

    def test_star_closer_filter_foul_discount_and_shock_veto(self) -> None:
        # Build 6 prior close games for a high-usage star closer vs a low-usage bench scrub
        games = []
        for idx in range(6):
            games.append(
                {
                    "event_id": str(100 + idx),
                    "date": f"2026110{idx + 1}",
                    "season": "2026-2027",
                    "home": "ORL",
                    "away": "CHA",
                    "q3_home_margin": 2,
                    "q4_home_net": 4,
                    "final_home_win": 1,
                    "closing_spread_abs": 3.0,
                    "fav_is_home": True,
                    "q3_end_home_wp": 0.60,
                    "q4_home_min": 0.45,
                    "q4_home_max": 1.0,
                    "players": {
                        "home": [
                            {
                                "id": "STAR1",
                                "name": "Franz Wagner",
                                "q13_pts": 15,
                                "q13_usg": 1200,
                                "q3_fouls": 2,
                                "q3_seen": 10,
                                "q3_shock": False,
                                "q4_pts": 9,
                                "q4_usg": 600,
                            },
                            {
                                "id": "BENCH1",
                                "name": "Bench Scrub",
                                "q13_pts": 2,
                                "q13_usg": 200,
                                "q3_fouls": 1,
                                "q3_seen": 3,
                                "q3_shock": False,
                                "q4_pts": 5,
                                "q4_usg": 300,
                            },
                        ],
                        "away": [],
                    },
                }
            )

        # Target game A: STAR1 healthy & 2 fouls (full weight), BENCH1 ignored (<3.5 ppg/q)
        base_target = {
            "event_id": "200",
            "date": "20261110",
            "season": "2026-2027",
            "home": "ORL",
            "away": "CHA",
            "q3_home_margin": 0,
            "q4_home_net": 5,
            "final_home_win": 1,
            "closing_spread_abs": 2.0,
            "fav_is_home": True,
            "q3_end_home_wp": 0.52,
            "q4_home_min": 0.35,
            "q4_home_max": 1.0,
        }
        g_clean = {
            **base_target,
            "players": {
                "home": [
                    {"id": "STAR1", "name": "Franz Wagner", "q13_pts": 16, "q13_usg": 1200, "q3_fouls": 2, "q3_seen": 10, "q3_shock": False, "q4_pts": 8, "q4_usg": 500},
                    {"id": "BENCH1", "name": "Bench Scrub", "q13_pts": 2, "q13_usg": 200, "q3_fouls": 0, "q3_seen": 2, "q3_shock": False, "q4_pts": 0, "q4_usg": 0},
                ],
                "away": [],
            },
        }
        g_foul4 = {
            **base_target,
            "players": {
                "home": [
                    {"id": "STAR1", "name": "Franz Wagner", "q13_pts": 16, "q13_usg": 1200, "q3_fouls": 4, "q3_seen": 10, "q3_shock": False, "q4_pts": 4, "q4_usg": 200},
                ],
                "away": [],
            },
        }
        g_shock = {
            **base_target,
            "players": {
                "home": [
                    {"id": "STAR1", "name": "Franz Wagner", "q13_pts": 16, "q13_usg": 1200, "q3_fouls": 2, "q3_seen": 5, "q3_shock": True, "q4_pts": 0, "q4_usg": 0},
                ],
                "away": [],
            },
        }
        en_clean, prof = compute_strict_pit_q4_surge_history(games + [g_clean])
        en_foul4, _ = compute_strict_pit_q4_surge_history(games + [g_foul4])
        en_shock, _ = compute_strict_pit_q4_surge_history(games + [g_shock])

        clean_surge = en_clean[-1]["pit"]["home_active_player_q4_surge"]
        foul4_surge = en_foul4[-1]["pit"]["home_active_player_q4_surge"]
        shock_surge = en_shock[-1]["pit"]["home_active_player_q4_surge"]

        self.assertGreater(clean_surge, 0.5)
        self.assertAlmostEqual(foul4_surge, 0.60 * clean_surge, places=3)
        self.assertEqual(shock_surge, 0.0)
        # Bench scrub must NOT appear in top_25_q4_surge_players
        names = [p["name"] for p in prof["top_25_q4_surge_players"]]
        self.assertIn("Franz Wagner", names)
        self.assertNotIn("Bench Scrub", names)

    def test_stern_market_q3_win_prob_monotonic(self) -> None:
        p_tied_even = stern_market_q3_home_win_prob(0, closing_spread_abs=0.0, fav_is_home=True)
        p_up4_fav = stern_market_q3_home_win_prob(4, closing_spread_abs=6.0, fav_is_home=True)
        p_dn4_dog = stern_market_q3_home_win_prob(-4, closing_spread_abs=6.0, fav_is_home=False)
        assert p_tied_even is not None and p_up4_fav is not None and p_dn4_dog is not None
        self.assertAlmostEqual(p_tied_even, 0.5, places=4)
        self.assertGreater(p_up4_fav, 0.70)
        self.assertLess(p_dn4_dog, 0.30)

    def test_l2_tape_replay_specialist_rebound_control_and_fail_closed(self) -> None:
        profiles = {
            "schema_version": Q4_SURGE_PROFILE_SCHEMA,
            "execution_mode": EXECUTION_MODE,
            "profile_sha256": "a" * 64,
            "teams": {
                # Dual strong Q4 matchup: PHX vs DAL
                "PHX": {"close_q4_shrunk": 1.2, "q4_surge_shrunk": 1.3, "star_close_q4_ppg_sum": 12.0},
                "DAL": {"close_q4_shrunk": 1.5, "q4_surge_shrunk": 1.4, "star_close_q4_ppg_sum": 11.0},
                # Specialist asymmetric Q4 matchup: CHA vs ATL (ATL >> CHA)
                "CHA": {"close_q4_shrunk": -2.0, "q4_surge_shrunk": -2.1, "star_close_q4_ppg_sum": 8.0},
                "ATL": {"close_q4_shrunk": 1.4, "q4_surge_shrunk": 1.2, "star_close_q4_ppg_sum": 14.0},
            },
        }

        def _game_rec(slug: str, away: str, home: str, phase: str, period: int, clock: float, a_sc: int, h_sc: int, a_mid: float, sz: float = 50.0) -> dict[str, Any]:
            h_mid = round(1.0 - a_mid, 2)
            return {
                "date_iso": "2026-12-26",
                "poly_slug": slug,
                "away_team": away,
                "home_team": home,
                "phase": phase,
                "live_status": {
                    "period": period,
                    "clock_secs": clock,
                    "display_clock": f"{int(clock // 60)}:{int(clock % 60):02d}",
                    "status_name": "STATUS_IN_PROGRESS",
                    "status_detail": f"Q{period}",
                    "away_score": a_sc,
                    "home_score": h_sc,
                },
                "away_l2": _make_book(round(a_mid - 0.01, 2), round(a_mid + 0.01, 2), sz),
                "home_l2": _make_book(round(h_mid - 0.01, 2), round(h_mid + 0.01, 2), sz),
            }

        raw_frames = [
            # Pre-run anchor frames in late Q3 (PHX mid = 0.50, DAL mid = 0.50)
            {"captured_utc_ms": 1_000_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 3, 90.0, 80, 80, 0.50),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 3, 90.0, 78, 80, 0.45),
            ]},
            {"captured_utc_ms": 1_010_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 3, 60.0, 81, 81, 0.50),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 3, 60.0, 79, 80, 0.48),
            ]},
            {"captured_utc_ms": 1_020_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 3, 30.0, 82, 82, 0.50),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 3, 30.0, 80, 80, 0.50),
            ]},
            # Q3 end dead-ball:
            # - CHA@ATL tied 80-80 -> Arm 1 posts passive bid for ATL (home) at 0.49
            # - PHX@DAL: DAL runs to 86-82 -> PHX drops to 0.43 (overshoot 700bp >= 500bp!) -> Arm 2 posts bid on PHX at 0.42; Control arms both sides at 0.40
            {"captured_utc_ms": 1_030_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_dead_ball_intermission", 3, 0.0, 82, 86, 0.43),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_dead_ball_intermission", 3, 0.0, 80, 80, 0.50),
            ]},
            # Early Q4:
            # - PHX drops further to ask=0.39 (strict 1c through Arm 2 bid 0.42 AND through Control 0.40!)
            # - ATL dips to ask=0.47 (strict 1c through Arm 1 bid 0.49!) -> Arm 1 fills ATL at 0.49
            {"captured_utc_ms": 1_040_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 4, 650.0, 82, 88, 0.38),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 4, 650.0, 84, 82, 0.54),
            ]},
            # Mid Q4 rebound:
            # - PHX rallies to mid=0.52 (bid=0.51 >= 0.42 + 0.06 + 0.01 = 0.49!) -> Arm 2 harvests +600bp Maker TP!
            # - DAL never drops to 0.39, so Control stays single-legged on PHX (away)
            {"captured_utc_ms": 1_050_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 4, 300.0, 96, 95, 0.52),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 4, 300.0, 90, 94, 0.35),
            ]},
            # Late Q4 DAL pulls away to win (PHX drops to 0.15) -> Control single-leg PHX loses!
            {"captured_utc_ms": 1_060_000, "games": [
                _game_rec("nba-phx-dal-2026-12-26", "PHX", "DAL", "in_play_live_active", 4, 30.0, 102, 110, 0.15),
                _game_rec("nba-cha-atl-2026-12-26", "CHA", "ATL", "in_play_live_active", 4, 30.0, 96, 105, 0.10),
            ]},
        ]

        with tempfile.TemporaryDirectory() as td:
            tape_p = Path(td) / "tape.jsonl"
            prof_p = Path(td) / "profiles.json"
            out_p = Path(td) / "outcomes.json"
            _write_chained_tape(tape_p, raw_frames)
            prof_p.write_text(json.dumps(profiles), encoding="utf-8")
            out_p.write_text(
                json.dumps(
                    {
                        "nba-phx-dal-2026-12-26": "DAL",
                        "nba-cha-atl-2026-12-26": "ATL",
                    }
                ),
                encoding="utf-8",
            )

            rep = replay_l2_tape_q4_surge_file(tape_p, prof_p, outcomes_path=out_p)
            self.assertEqual(rep["schema_version"], Q4_SURGE_L2_REPLAY_SCHEMA)
            self.assertFalse(rep["executable"])

            # Arm 1: ATL entered at 0.49 and won -> +5100bp
            a1 = rep["arms"]["q4_surge_specialist_spread"]
            self.assertEqual(a1["trades_filled"], 1)
            self.assertAlmostEqual(a1["total_pnl_bps"], 5100.0)

            # Arm 2: PHX entered at 0.42 on dead-ball overshoot and harvested +600bp Maker TP!
            a2 = rep["arms"]["q3_close_double_sided_rebound"]
            self.assertEqual(a2["trades_filled"], 1)
            self.assertAlmostEqual(a2["total_pnl_bps"], 600.0)
            self.assertEqual(a2["sample_trades"][0]["exit_reason"], "maker_rebound_tp")

            # Control: Naive passive straddle got single-leg filled on PHX at 0.40 and DAL won -> -4000bp!
            ctrl = rep["arms"]["control_naive_passive_double_straddle"]
            self.assertEqual(ctrl["trades_filled"], 1)
            self.assertAlmostEqual(ctrl["total_pnl_bps"], -4000.0)

            # Invalid outcome team must fail closed
            with self.assertRaises(ValueError):
                replay_l2_tape_q4_surge(
                    tape_p,
                    profiles,
                    outcomes_by_slug={"nba-cha-atl-2026-12-26": "LAL"},
                )

    def test_illiquid_terminal_exit_marks_unevaluable_fail_closed(self) -> None:
        profiles = {
            "schema_version": Q4_SURGE_PROFILE_SCHEMA,
            "execution_mode": EXECUTION_MODE,
            "profile_sha256": "b" * 64,
            "teams": {
                "CHA": {"close_q4_shrunk": -2.0, "q4_surge_shrunk": -2.0},
                "ATL": {"close_q4_shrunk": 1.5, "q4_surge_shrunk": 1.5},
            },
        }
        raw_frames = [
            {
                "captured_utc_ms": 1_000_000,
                "games": [
                    {
                        "date_iso": "2026-12-26",
                        "poly_slug": "nba-cha-atl-2026-12-26",
                        "away_team": "CHA",
                        "home_team": "ATL",
                        "phase": "in_play_dead_ball_intermission",
                        "live_status": {"period": 3, "clock_secs": 0.0, "away_score": 80, "home_score": 80},
                        "away_l2": _make_book(0.49, 0.51, 50.0),
                        "home_l2": _make_book(0.49, 0.51, 50.0),
                    }
                ],
            },
            {
                "captured_utc_ms": 1_010_000,
                "games": [
                    {
                        "date_iso": "2026-12-26",
                        "poly_slug": "nba-cha-atl-2026-12-26",
                        "away_team": "CHA",
                        "home_team": "ATL",
                        "phase": "in_play_live_active",
                        "live_status": {"period": 4, "clock_secs": 600.0, "away_score": 84, "home_score": 80},
                        "away_l2": _make_book(0.52, 0.54, 50.0),
                        # Home ask <= 0.48 with 50 shares fills Arm 1 bid at 0.49, but bid has only 5 shares (<25)!
                        "home_l2": {
                            "best_bid": 0.46,
                            "best_ask": 0.48,
                            "mid_price": 0.47,
                            "crossed": False,
                            "bids": [{"price": 0.46, "size_shares": 5.0}],
                            "asks": [{"price": 0.48, "size_shares": 50.0}],
                        },
                    }
                ],
            },
        ]
        with tempfile.TemporaryDirectory() as td:
            tape_p = Path(td) / "illiquid.jsonl"
            _write_chained_tape(tape_p, raw_frames)
            rep = replay_l2_tape_q4_surge(tape_p, profiles, spec=Q4L2ReplaySpec(clip_shares=25.0))
            a1 = rep["arms"]["q4_surge_specialist_spread"]
            self.assertEqual(a1["verdict"], "UNEVALUABLE_ILLIQUID_EXIT")
            self.assertEqual(a1["unclosed_illiquid_positions"], 1)
            self.assertIsNone(a1["total_pnl_bps"])

    def test_run_q4_surge_study_file_cli_roundtrip(self) -> None:
        games = [
            {
                "event_id": "1",
                "date": "20261101",
                "season": "2026-2027",
                "home": "ORL",
                "away": "CHA",
                "q3_home_margin": 1,
                "q4_home_net": 5,
                "final_home_win": 1,
                "closing_spread_abs": 2.5,
                "fav_is_home": True,
                "q3_end_home_wp": 0.58,
                "q4_home_min": 0.40,
                "q4_home_max": 1.0,
                "players": {"home": [], "away": []},
            }
        ]
        with tempfile.TemporaryDirectory() as td:
            ds = Path(td) / "games.json"
            pf = Path(td) / "profiles.json"
            ds.write_text(json.dumps(games), encoding="utf-8")
            rep = run_q4_surge_study_file(ds, profiles_out_path=pf)
            self.assertEqual(rep["schema_version"], Q4_SURGE_STUDY_SCHEMA)
            self.assertFalse(rep["executable"])
            self.assertTrue(pf.exists())
            prof = json.loads(pf.read_text(encoding="utf-8"))
            self.assertEqual(prof["schema_version"], Q4_SURGE_PROFILE_SCHEMA)

    def test_arm1_cancels_stale_resting_bid_after_ttl_or_late_q4_clock(self) -> None:
        """Arm 1 must cancel unfilled Q3-end resting bids past TTL or Q4 < 480s to avoid late toxic fills."""
        profiles = {
            "schema_version": Q4_SURGE_PROFILE_SCHEMA,
            "execution_mode": EXECUTION_MODE,
            "profile_sha256": "c" * 64,
            "teams": {
                "CHA": {"close_q4_shrunk": -2.0, "q4_surge_shrunk": -2.0},
                "ATL": {"close_q4_shrunk": 1.5, "q4_surge_shrunk": 1.5},
            },
        }
        raw_frames = [
            # Q3 end dead-ball: Arm 1 posts ATL bid at 0.52
            {
                "captured_utc_ms": 1_000_000,
                "games": [
                    {
                        "date_iso": "2026-12-26",
                        "poly_slug": "nba-cha-atl-2026-12-26",
                        "away_team": "CHA",
                        "home_team": "ATL",
                        "phase": "in_play_dead_ball_intermission",
                        "live_status": {"period": 3, "clock_secs": 0.0, "away_score": 92, "home_score": 89},
                        "away_l2": _make_book(0.47, 0.48, 50.0),
                        "home_l2": _make_book(0.52, 0.53, 50.0),
                    }
                ],
            },
            # Early Q4: ATL surges to 0.79/0.80 -> resting 0.52 bid stays unfilled
            {
                "captured_utc_ms": 1_120_000,
                "games": [
                    {
                        "date_iso": "2026-12-26",
                        "poly_slug": "nba-cha-atl-2026-12-26",
                        "away_team": "CHA",
                        "home_team": "ATL",
                        "phase": "in_play_live_active",
                        "live_status": {"period": 4, "clock_secs": 540.0, "away_score": 97, "home_score": 103},
                        "away_l2": _make_book(0.20, 0.21, 50.0),
                        "home_l2": _make_book(0.79, 0.80, 50.0),
                    }
                ],
            },
            # Late Q4 (47.6s left, 28m later): ATL collapses to 0.41/0.42 -> MUST cancel, NOT fill!
            {
                "captured_utc_ms": 2_680_000,
                "games": [
                    {
                        "date_iso": "2026-12-26",
                        "poly_slug": "nba-cha-atl-2026-12-26",
                        "away_team": "CHA",
                        "home_team": "ATL",
                        "phase": "in_play_live_active",
                        "live_status": {"period": 4, "clock_secs": 47.6, "away_score": 108, "home_score": 107},
                        "away_l2": _make_book(0.58, 0.59, 50.0),
                        "home_l2": _make_book(0.41, 0.42, 50.0),
                    }
                ],
            },
        ]
        with tempfile.TemporaryDirectory() as td:
            tape_p = Path(td) / "late_cancel.jsonl"
            _write_chained_tape(tape_p, raw_frames)
            rep = replay_l2_tape_q4_surge(
                tape_p,
                profiles,
                spec=Q4L2ReplaySpec(clip_shares=25.0),
                outcomes_by_slug={"nba-cha-atl-2026-12-26": "CHA"},
            )
            a1 = rep["arms"]["q4_surge_specialist_spread"]
            self.assertEqual(a1["trades_filled"], 0)
            self.assertEqual(a1["quotes_canceled_fail_closed"], 1)


if __name__ == "__main__":
    unittest.main()
