"""Unit tests for multi-month Kalshi 1m top-of-book NBA in-play falsification study."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.inplay import InPlayModelSpec
from python.nba_backtest.kalshi_study import (
    KALSHI_STUDY_FIDELITY,
    _process_single_kalshi_game,
    run_kalshi_inplay_falsification_study,
)


class TestKalshiInPlayStudy(unittest.TestCase):
    def test_process_single_kalshi_game_rejects_winner_mismatch_and_extracts_real_quotes(self) -> None:
        item = {
            "date_iso": "2026-11-15",
            "away_team": "IND",
            "home_team": "PHI",
            "espn_winner": "PHI",
            "tipoff_ts": 1_794_762_000,
            "ev_id": "401900001",
        }

        def fake_fetch_mismatch(url: str) -> dict:
            if "/events/" in url:
                return {
                    "markets": [
                        {"ticker": "KXNBAGAME-26NOV15INDPHI-IND", "status": "finalized", "result": "yes"},
                        {"ticker": "KXNBAGAME-26NOV15INDPHI-PHI", "status": "finalized", "result": "no"},
                    ]
                }
            raise AssertionError(f"Unexpected fetch after mismatch: {url}")

        rows, exc = _process_single_kalshi_game(
            item, tipoff_freeze_seconds=180, dead_ball_buffer_secs=60, fetch_fn=fake_fetch_mismatch
        )
        self.assertEqual(rows, [])
        assert exc is not None
        self.assertIn("winner_mismatch", exc["reason"])

        def fake_fetch_ok(url: str) -> dict:
            if "/events/" in url:
                return {
                    "markets": [
                        {
                            "ticker": "KXNBAGAME-26NOV15INDPHI-IND",
                            "status": "finalized",
                            "result": "no",
                            "settlement_ts": "2026-11-15T20:32:09Z",
                        },
                        {
                            "ticker": "KXNBAGAME-26NOV15INDPHI-PHI",
                            "status": "finalized",
                            "result": "yes",
                            "settlement_ts": "2026-11-15T20:32:09Z",
                        },
                    ]
                }
            if "espn.com" in url:
                return {
                    "plays": [
                        {
                            "wallclock": "2026-11-15T18:40:00Z",
                            "period": {"number": 2},
                            "clock": {"displayValue": "0.0"},
                            "awayScore": 48,
                            "homeScore": 60,
                            "type": {"text": "End Period"},
                        },
                        {
                            "wallclock": "2026-11-15T18:55:00Z",
                            "period": {"number": 3},
                            "clock": {"displayValue": "11:45"},
                            "awayScore": 48,
                            "homeScore": 62,
                            "type": {"text": "Jump Shot"},
                        },
                    ]
                }
            # Kalshi candles: one strictly pre-tipoff, one strictly inside halftime window, one +5m post-resume
            return {
                "candlesticks": [
                    {
                        "end_period_ts": 1_794_761_700,
                        "yes_bid": {"close_dollars": "0.4900"},
                        "yes_ask": {"close_dollars": "0.5100"},
                    },
                    {
                        "end_period_ts": 1_794_768_120,  # 2026-11-15T18:42:00Z (inside halftime!)
                        "yes_bid": {"close_dollars": "0.2200"},
                        "yes_ask": {"close_dollars": "0.2400"},
                    },
                    {
                        "end_period_ts": 1_794_769_200,  # 2026-11-15T19:00:00Z (+5m post Q3 start!)
                        "yes_bid": {"close_dollars": "0.1800"},
                        "yes_ask": {"close_dollars": "0.2000"},
                    },
                ]
            }

        ok_rows, ok_exc = _process_single_kalshi_game(
            item, tipoff_freeze_seconds=180, dead_ball_buffer_secs=60, fetch_fn=fake_fetch_ok
        )
        self.assertIsNone(ok_exc)
        self.assertEqual(len(ok_rows), 1)
        row = ok_rows[0]
        self.assertEqual(row["regime"], "halftime")
        self.assertAlmostEqual(row["kalshi_away_bid"], 0.22, places=4)
        self.assertAlmostEqual(row["kalshi_away_ask"], 0.24, places=4)
        self.assertAlmostEqual(row["kalshi_post_5m_away_mid"], 0.19, places=4)
        self.assertIsNotNone(row["settled_utc_ms"])

    def test_falsification_study_calibration_real_ask_pnl_and_pit_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "kalshi_study.jsonl"
            base = [
                {
                    "date_iso": f"2026-11-{10 + i:02d}",
                    "poly_slug": f"nba-ind-phi-2026-11-{10 + i:02d}",
                    "kalshi_event_ticker": f"KXNBAGAME-26NOV{10 + i:02d}INDPHI",
                    "away_team": "IND",
                    "home_team": "PHI",
                    "tipoff_utc_s": 1_794_300_000 + i * 86_400,
                    "settled_utc_ms": (1_794_310_000 + i * 86_400) * 1000,
                    "winner_team": "PHI",
                    "pregame_candle_end_ts": 1_794_299_700 + i * 86_400,
                    "pregame_away_prob": 0.50,
                    "regime": "halftime",
                    "period": 2,
                    "secs_remaining": 1440,
                    "away_score": 45,
                    "home_score": 57,
                    "score_diff": -12,
                    "checkpoint_wallclock_s": 1_794_303_600 + i * 86_400,
                    "next_play_wallclock_s": 1_794_304_500 + i * 86_400,
                    "kalshi_live_candle_end_ts": 1_794_303_720 + i * 86_400,
                    "kalshi_away_bid": 0.24,
                    "kalshi_away_ask": 0.26,
                    "kalshi_away_mid": 0.25,
                    "kalshi_spread_bps": 200.0,
                    "kalshi_post_5m_ts": 1_794_304_800 + i * 86_400,
                    "kalshi_post_5m_away_mid": 0.20,
                }
                for i in range(3)
            ]
            ds.write_text("\n".join(json.dumps(r) for r in base) + "\n", encoding="utf-8")
            rep = run_kalshi_inplay_falsification_study(ds)
            self.assertEqual(rep["data_fidelity"], KALSHI_STUDY_FIDELITY)
            self.assertEqual(rep["halftime_games"], 3)
            b_60_80 = next(
                b for b in rep["halftime_calibration_buckets"] if b["bucket"] == "0.60-0.80"
            )
            self.assertEqual(b_60_80["n"], 3)
            self.assertEqual(b_60_80["actual_win_rate"], 1.0)
            # Home ask = 1 - 0.24 = 0.76, Stern(sigma=14, +12 at half) ~ 0.878 -> positive real-ask trades!
            arm_poly = next(
                a for a in rep["arms_full"] if a["arm"] == "halftime_stern_poly_v2_fee_proxy"
            )
            self.assertEqual(arm_poly["trades"], 3)
            self.assertEqual(arm_poly["leader_buy_trades"], 3)
            self.assertGreater(arm_poly["total_pnl_usd"], 0.0)
            self.assertEqual(arm_poly["max_drawdown_pct"], 0.0)

            # Non-intermission regime (timeout) must fail closed!
            bad = [dict(r) for r in base]
            bad[0]["regime"] = "timeout"
            ds.write_text("\n".join(json.dumps(r) for r in bad) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                run_kalshi_inplay_falsification_study(ds)

            # Pre-game candle inside tipoff freeze window must fail closed!
            bad_pre = [dict(r) for r in base]
            bad_pre[0]["pregame_candle_end_ts"] = bad_pre[0]["tipoff_utc_s"] - 10
            ds.write_text("\n".join(json.dumps(r) for r in bad_pre) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                run_kalshi_inplay_falsification_study(ds)

    def test_quarter_break_calibration_dedups_by_game_and_preserves_restoring_kappa(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "qb_dedup.jsonl"
            q1 = {
                "date_iso": "2026-11-10",
                "poly_slug": "nba-ind-phi-2026-11-10",
                "kalshi_event_ticker": "KXNBAGAME-26NOV10INDPHI",
                "away_team": "IND",
                "home_team": "PHI",
                "tipoff_utc_s": 1_794_300_000,
                "settled_utc_ms": 1_794_310_000_000,
                "winner_team": "PHI",
                "pregame_candle_end_ts": 1_794_299_700,
                "pregame_away_prob": 0.50,
                "regime": "quarter_break",
                "period": 1,
                "secs_remaining": 2160,
                "away_score": 20,
                "home_score": 32,
                "score_diff": -12,
                "checkpoint_wallclock_s": 1_794_301_800,
                "next_play_wallclock_s": 1_794_302_100,
                "kalshi_live_candle_end_ts": 1_794_301_920,
                "kalshi_away_bid": 0.29,
                "kalshi_away_ask": 0.31,
                "kalshi_away_mid": 0.30,
                "kalshi_spread_bps": 200.0,
            }
            q3 = dict(q1)
            q3["period"] = 3
            q3["secs_remaining"] = 720
            q3["checkpoint_wallclock_s"] = 1_794_305_800
            q3["next_play_wallclock_s"] = 1_794_306_100
            q3["kalshi_live_candle_end_ts"] = 1_794_305_920
            ht = dict(q1)
            ht["regime"] = "halftime"
            ht["period"] = 2
            ht["secs_remaining"] = 1440
            ht["checkpoint_wallclock_s"] = 1_794_303_600
            ht["next_play_wallclock_s"] = 1_794_304_500
            ht["kalshi_live_candle_end_ts"] = 1_794_303_720
            ds.write_text(
                "\n".join(json.dumps(r) for r in (q1, ht, q3)) + "\n", encoding="utf-8"
            )
            rep_k0 = run_kalshi_inplay_falsification_study(
                ds, spec=InPlayModelSpec(restoring_kappa=0.0)
            )
            rep_k8 = run_kalshi_inplay_falsification_study(
                ds, spec=InPlayModelSpec(restoring_kappa=0.08)
            )
            # Same game's Q1 and Q3 breaks must count as n=1 independent game in 0.60-0.80 bucket!
            b_qb = next(
                b for b in rep_k0["quarter_break_calibration_buckets"] if b["bucket"] == "0.60-0.80"
            )
            self.assertEqual(b_qb["n"], 1)
            # Caller's restoring_kappa=0.0 must be preserved in sigma sensitivity Brier!
            brier_k0 = rep_k0["sigma_sensitivity_halftime_full"]["sigmas"]["14.0"]["brier"]
            brier_k8 = rep_k8["sigma_sensitivity_halftime_full"]["sigmas"]["14.0"]["brier"]
            self.assertNotAlmostEqual(brier_k0, brier_k8, places=4)

            # Symmetric 0.40/0.60 and 0.20/0.80 boundaries regardless of home/away orientation
            for p_away, expected_buckets in (
                (0.40, ("0.40-0.60", "0.60-0.80")),
                (0.60, ("0.40-0.60", "0.60-0.80")),
                (0.20, ("0.20-0.40", "0.80-1.00")),
                (0.80, ("0.20-0.40", "0.80-1.00")),
            ):
                row_sym = dict(ht)
                row_sym["kalshi_away_bid"] = round(p_away - 0.01, 4)
                row_sym["kalshi_away_ask"] = round(p_away + 0.01, 4)
                row_sym["kalshi_away_mid"] = p_away
                ds.write_text(json.dumps(row_sym) + "\n", encoding="utf-8")
                rep_sym = run_kalshi_inplay_falsification_study(ds)
                by_b = {b["bucket"]: b["n"] for b in rep_sym["halftime_calibration_buckets"]}
                for b_name in expected_buckets:
                    self.assertEqual(by_b[b_name], 1)


if __name__ == "__main__":
    unittest.main()
