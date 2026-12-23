"""Unit tests for live in-play NBA dead-ball extraction, Stern/Gabel-Redner math, and PIT backtest."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.inplay import (
    INPLAY_DATA_FIDELITY,
    InPlayModelSpec,
    compute_inplay_fair_prob_l2,
    compute_stern_gabel_redner_prob,
    extract_dead_ball_checkpoints,
    run_inplay_backtest,
)


class TestSternAndDeadBallExtraction(unittest.TestCase):
    def test_stern_gabel_redner_monotonicity_and_restoring_force(self) -> None:
        # Equal teams tied at halftime -> 0.50
        p_tied = compute_stern_gabel_redner_prob(0.50, 0, 1440)
        self.assertAlmostEqual(p_tied, 0.50, places=4)
        # Up 12 points at halftime -> strong favorite (> 0.80)
        p_up12 = compute_stern_gabel_redner_prob(0.50, 12, 1440)
        self.assertGreater(p_up12, 0.80)
        # Same +12 lead with 3 minutes left is much safer than at halftime
        p_up12_late = compute_stern_gabel_redner_prob(0.50, 12, 180)
        self.assertGreater(p_up12_late, p_up12)
        # Gabel-Redner restoring force slightly attenuates early lead vs pure Stern (kappa=0)
        pure_stern = compute_stern_gabel_redner_prob(
            0.50, 15, 2160, spec=InPlayModelSpec(restoring_kappa=0.0)
        )
        gr_stern = compute_stern_gabel_redner_prob(
            0.50, 15, 2160, spec=InPlayModelSpec(restoring_kappa=0.08)
        )
        self.assertLess(gr_stern, pure_stern)

        # Extreme Stern probabilities (> 0.99 or < 0.01) must remain monotonic in L2 fusion
        p_lead23 = compute_stern_gabel_redner_prob(
            0.50, 23, 1440, spec=InPlayModelSpec(sigma_full_pts=12.0)
        )
        p_lead24 = compute_stern_gabel_redner_prob(
            0.50, 24, 1440, spec=InPlayModelSpec(sigma_full_pts=12.0)
        )
        self.assertGreater(p_lead24, 0.99)
        l2_23 = compute_inplay_fair_prob_l2(0.80, kalshi_live_mid=0.85, stern_gr_prob=p_lead23)
        l2_24 = compute_inplay_fair_prob_l2(0.80, kalshi_live_mid=0.85, stern_gr_prob=p_lead24)
        self.assertGreater(l2_24, l2_23)

    def test_extract_dead_ball_checkpoints_enforces_stoppage_span_and_run_calc(self) -> None:
        plays = [
            {
                "wallclock": "2026-12-20T20:10:00Z",
                "period": {"number": 2},
                "clock": {"displayValue": "3:00"},
                "awayScore": 40,
                "homeScore": 40,
                "type": {"text": "Jump Shot"},
            },
            {
                "wallclock": "2026-12-20T20:15:00Z",
                "period": {"number": 2},
                "clock": {"displayValue": "0.0"},
                "awayScore": 42,
                "homeScore": 52,
                "type": {"text": "End Period"},
            },
            # Q3 starts 15 minutes later -> valid halftime checkpoint!
            {
                "wallclock": "2026-12-20T20:30:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "11:45"},
                "awayScore": 42,
                "homeScore": 54,
                "type": {"text": "Driving Layup"},
            },
            # Short 40s timeout -> must be skipped (< 120s minimum span)
            {
                "wallclock": "2026-12-20T20:35:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "9:00"},
                "awayScore": 45,
                "homeScore": 56,
                "type": {"text": "Full Timeout"},
            },
            {
                "wallclock": "2026-12-20T20:35:40Z",
                "period": {"number": 3},
                "clock": {"displayValue": "8:45"},
                "awayScore": 47,
                "homeScore": 56,
                "type": {"text": "Jump Shot"},
            },
        ]
        cps = extract_dead_ball_checkpoints(plays)
        self.assertEqual(len(cps), 1)
        cp = cps[0]
        self.assertEqual(cp["regime"], "halftime")
        self.assertEqual(cp["score_diff"], -10)
        # Home went on a 12-2 run (-10 net for away) over the last 3m of Q2
        self.assertEqual(cp["run_last_3m_net"], -10)
        self.assertEqual(cp["stoppage_secs"], 900)

    def test_extract_dead_ball_rejects_missing_resume_wallclock_and_missing_scores(self) -> None:
        # Case 1: play resuming after timeout lacks wallclock -> must NOT bridge to a later play!
        plays_gap = [
            {
                "wallclock": "2026-12-20T20:00:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "9:00"},
                "awayScore": 60,
                "homeScore": 62,
                "type": {"text": "Full Timeout"},
            },
            {
                # Missing wallclock, but clock moved to 8:45 (live play resumed!)
                "period": {"number": 3},
                "clock": {"displayValue": "8:45"},
                "awayScore": 62,
                "homeScore": 62,
                "type": {"text": "Jump Shot"},
            },
            {
                "wallclock": "2026-12-20T20:05:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "8:20"},
                "awayScore": 62,
                "homeScore": 65,
                "type": {"text": "Three Point Jump Shot"},
            },
        ]
        self.assertEqual(extract_dead_ball_checkpoints(plays_gap), [])

        # Case 2: halftime End Period missing scores -> must NOT fabricate 0-0!
        plays_missing_score = [
            {
                "wallclock": "2026-12-20T20:15:00Z",
                "period": {"number": 2},
                "clock": {"displayValue": "0.0"},
                "type": {"text": "End Period"},
            },
            {
                "wallclock": "2026-12-20T20:30:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "11:45"},
                "awayScore": 50,
                "homeScore": 52,
                "type": {"text": "Driving Layup"},
            },
        ]
        self.assertEqual(extract_dead_ball_checkpoints(plays_missing_score), [])

        # Case 3: truncated Q3 play log lacking a 3-minute lookback baseline -> run_last_3m_net must be None (not 0-0)!
        plays_truncated = [
            {
                "wallclock": "2026-12-20T20:40:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "11:00"},
                "awayScore": 60,
                "homeScore": 80,
                "type": {"text": "Jump Shot"},
            },
            {
                "wallclock": "2026-12-20T20:43:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "9:00"},
                "awayScore": 70,
                "homeScore": 80,
                "type": {"text": "Full Timeout"},
            },
            {
                "wallclock": "2026-12-20T20:46:00Z",
                "period": {"number": 3},
                "clock": {"displayValue": "8:45"},
                "awayScore": 70,
                "homeScore": 82,
                "type": {"text": "Driving Layup"},
            },
        ]
        cps_trunc = extract_dead_ball_checkpoints(plays_truncated)
        self.assertEqual(len(cps_trunc), 1)
        self.assertIsNone(cps_trunc[0]["run_last_3m_net"])


class TestInPlayBacktest(unittest.TestCase):
    def test_backtest_evaluates_arms_and_rejects_pit_violations(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "inplay.jsonl"
            rows = [
                {
                    "date_iso": "2026-12-18",
                    "poly_slug": "nba-lal-bos-2026-12-18",
                    "away_team": "LAL",
                    "home_team": "BOS",
                    "tipoff_utc_s": 1_797_640_000,
                    "settled_utc_ms": 1_797_650_000_000,
                    "winner_team": "LAL",
                    "pregame_away_prob": 0.65,
                    "regime": "halftime",
                    "period": 2,
                    "secs_remaining": 1440,
                    "away_score": 50,
                    "home_score": 52,
                    "score_diff": -2,
                    "run_last_3m_net": -10,
                    "checkpoint_wallclock_s": 1_797_643_600,
                    "next_play_wallclock_s": 1_797_644_500,
                    "stoppage_secs": 900,
                    "poly_live_ts": 1_797_643_720,
                    "poly_live_away_px": 0.42,
                    "poly_post_5m_away_px": 0.50,
                    "kalshi_live_candle_end_ts": 1_797_643_720,
                    "kalshi_live_away_mid": 0.54,
                },
                {
                    "date_iso": "2026-12-19",
                    "poly_slug": "nba-okc-den-2026-12-19",
                    "away_team": "OKC",
                    "home_team": "DEN",
                    "tipoff_utc_s": 1_797_726_400,
                    "settled_utc_ms": 1_797_736_400_000,
                    "winner_team": "DEN",
                    "pregame_away_prob": 0.50,
                    "regime": "quarter_break",
                    "period": 3,
                    "secs_remaining": 720,
                    "away_score": 78,
                    "home_score": 80,
                    "score_diff": -2,
                    "run_last_3m_net": -2,
                    "checkpoint_wallclock_s": 1_797_732_000,
                    "next_play_wallclock_s": 1_797_732_200,
                    "stoppage_secs": 200,
                    "poly_live_ts": 1_797_732_080,
                    "poly_live_away_px": 0.44,
                    "poly_post_5m_away_px": 0.43,
                    "kalshi_live_candle_end_ts": 1_797_732_080,
                    "kalshi_live_away_mid": 0.44,
                },
            ]
            ds.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            report = run_inplay_backtest(ds, slippage_bps_list=(50,))
            self.assertEqual(report["data_fidelity"], INPLAY_DATA_FIDELITY)
            self.assertFalse(report["maker_backtest_supported"])
            self.assertEqual(report["total_games"], 2)
            self.assertEqual(report["total_checkpoints"], 2)
            # Both Kalshi-L2 and Stern-GR fire on game 1 and win!
            arms_by_name = {a["arm"]: a for a in report["arms_full"]}
            self.assertEqual(arms_by_name["inplay_kalshi_l2_taker"]["trades"], 1)
            self.assertGreater(arms_by_name["inplay_kalshi_l2_taker"]["total_pnl_usd"], 0.0)
            self.assertEqual(arms_by_name["inplay_stern_gr_taker"]["trades"], 1)
            self.assertEqual(arms_by_name["inplay_stern_gr_taker"]["trailer_fade_trades"], 1)
            self.assertGreater(
                arms_by_name["inplay_stern_gr_taker"]["mean_markout_5m_bps"], 0.0
            )
            self.assertEqual(arms_by_name["inplay_kalshi_l2_taker"]["max_drawdown_pct"], 0.0)

            # Bar inside active play (only 10s before next play) -> must fail closed!
            bad_rows = [dict(r) for r in rows]
            bad_rows[0]["poly_live_ts"] = bad_rows[0]["next_play_wallclock_s"] - 10
            ds.write_text("\n".join(json.dumps(r) for r in bad_rows) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                run_inplay_backtest(ds)

            # Kalshi midpoint without timestamp -> must fail closed!
            bad_k = [dict(r) for r in rows]
            bad_k[0]["kalshi_live_candle_end_ts"] = None
            ds.write_text("\n".join(json.dumps(r) for r in bad_k) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                run_inplay_backtest(ds)

            # Future Kalshi candle after poly_live_ts (even inside dead-ball window) -> must fail closed!
            future_k = [dict(r) for r in rows]
            future_k[0]["kalshi_live_candle_end_ts"] = future_k[0]["poly_live_ts"] + 60
            ds.write_text("\n".join(json.dumps(r) for r in future_k) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                run_inplay_backtest(ds)

    def test_same_game_multiple_checkpoints_do_not_inflate_binomial_z(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "dup_game.jsonl"
            cp1 = {
                "date_iso": "2026-12-18",
                "poly_slug": "nba-lal-bos-2026-12-18",
                "away_team": "LAL",
                "home_team": "BOS",
                "tipoff_utc_s": 1_797_640_000,
                "settled_utc_ms": 1_797_650_000_000,
                "winner_team": "LAL",
                "pregame_away_prob": 0.50,
                "regime": "quarter_break",
                "period": 1,
                "secs_remaining": 2160,
                "away_score": 25,
                "home_score": 25,
                "score_diff": 0,
                "run_last_3m_net": 0,
                "checkpoint_wallclock_s": 1_797_641_000,
                "next_play_wallclock_s": 1_797_641_300,
                "stoppage_secs": 300,
                "poly_live_ts": 1_797_641_120,
                "poly_live_away_px": 0.50,
                "poly_post_5m_away_px": 0.52,
                "kalshi_live_candle_end_ts": 1_797_641_120,
                "kalshi_live_away_mid": 0.54,
            }
            cp2 = dict(cp1)
            cp2["regime"] = "halftime"
            cp2["period"] = 2
            cp2["secs_remaining"] = 1440
            cp2["checkpoint_wallclock_s"] = 1_797_642_000
            cp2["next_play_wallclock_s"] = 1_797_642_300
            cp2["poly_live_ts"] = 1_797_642_120
            cp2["kalshi_live_candle_end_ts"] = 1_797_642_120
            # Add an ex-post timeout row that must be excluded from default strict-PIT trading arms!
            cp_timeout = dict(cp1)
            cp_timeout["regime"] = "timeout"
            cp_timeout["checkpoint_wallclock_s"] = 1_797_643_000
            cp_timeout["next_play_wallclock_s"] = 1_797_643_300
            cp_timeout["poly_live_ts"] = 1_797_643_120
            cp_timeout["kalshi_live_candle_end_ts"] = 1_797_643_120
            ds.write_text(
                "\n".join(json.dumps(x) for x in (cp1, cp2, cp_timeout)) + "\n",
                encoding="utf-8",
            )
            rep = run_inplay_backtest(ds, slippage_bps_list=(0,))
            ctrl = next(a for a in rep["arms_full"] if a["arm"] == "inplay_raw_kalshi_control")
            self.assertEqual(ctrl["trades"], 2)
            self.assertEqual(ctrl["games_traded"], 1)
            # One independent game win at entry=0.50 -> z = (1 - 0.5)/sqrt(0.25) = 1.0 (NOT 1.414!)
            self.assertAlmostEqual(ctrl["binomial_z_vs_entry"], 1.0, places=3)


if __name__ == "__main__":
    unittest.main()
