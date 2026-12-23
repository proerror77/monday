"""Unit tests for strict-PIT NBA prediction model and trailing dip-buying study."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.prediction_dip_study import (
    PREDICTION_DIP_REPORT_SCHEMA,
    PREDICTION_DIP_ROW_SCHEMA,
    _enrich_game_with_kalshi_and_intermissions,
    compute_strict_pit_season_features,
    run_prediction_and_dip_study,
)


class TestPredictionDipStudy(unittest.TestCase):
    def test_day_batch_pit_season_features_never_leak_same_day_outcomes(self) -> None:
        games = [
            {
                "date_iso": "2026-10-22",
                "ev_id": "1",
                "away_team": "BOS",
                "home_team": "NYK",
                "winner_team": "BOS",
                "final_away_score": 120,
                "final_home_score": 100,
                "tipoff_utc_s": 1_792_700_000,
            },
            # Same-day game: BOS plays twice hypothetically -> must still see pre-day 1500 Elo!
            {
                "date_iso": "2026-10-22",
                "ev_id": "2",
                "away_team": "BOS",
                "home_team": "MIA",
                "winner_team": "MIA",
                "final_away_score": 95,
                "final_home_score": 110,
                "tipoff_utc_s": 1_792_710_000,
            },
            # Next day: BOS is on a back-to-back (rest_days == 1, is_b2b == 1) and sees day-1 updates
            {
                "date_iso": "2026-10-23",
                "ev_id": "3",
                "away_team": "BOS",
                "home_team": "ORL",
                "winner_team": "BOS",
                "final_away_score": 108,
                "final_home_score": 102,
                "tipoff_utc_s": 1_792_790_000,
            },
        ]
        enriched = compute_strict_pit_season_features(games)
        self.assertEqual(enriched[0]["features"]["away_elo"], 1500.0)
        self.assertEqual(enriched[1]["features"]["away_elo"], 1500.0)
        self.assertEqual(enriched[1]["features"]["away_games_played"], 0)
        self.assertEqual(enriched[2]["features"]["away_games_played"], 2)
        self.assertEqual(enriched[2]["features"]["away_is_b2b"], 1)
        self.assertEqual(enriched[2]["features"]["home_is_b2b"], 0)
        self.assertEqual(enriched[2]["features"]["b2b_diff"], 1)

    def test_walkforward_prediction_and_passive_dip_trade_through_proxy(self) -> None:
        rows = []
        base_tip = 1_793_570_000
        for i in range(60):
            day = i // 2
            month = 11 if day < 30 else 12
            dom = (day + 1) if day < 30 else (day - 29)
            date_iso = f"2026-{month:02d}-{dom:02d}"
            tip = base_tip + day * 86_400 + (i % 2) * 1800
            away_strong = (i % 2 == 0)
            away_won = away_strong if (i % 5 != 0) else (not away_strong)
            rows.append(
                {
                    "schema_version": PREDICTION_DIP_ROW_SCHEMA,
                    "data_fidelity": "KALSHI_1M_TOP_OF_BOOK_TRADE_THROUGH_PROXY_NO_L2_QUEUE",
                    "date_iso": date_iso,
                    "poly_slug": f"nba-bos-orl-{date_iso}-{i:02d}",
                    "kalshi_event_ticker": f"KXNBAGAME-TEST-{i:02d}",
                    "away_team": "BOS",
                    "home_team": "ORL",
                    "winner_team": "BOS" if away_won else "ORL",
                    "final_away_score": 112 if away_won else 98,
                    "final_home_score": 98 if away_won else 112,
                    "tipoff_utc_s": tip,
                    "settled_utc_ms": (tip + 10_800) * 1000,
                    "pregame_candle_end_ts": tip - 240,
                    "pregame_away_bid": 0.64 if away_strong else 0.34,
                    "pregame_away_ask": 0.66 if away_strong else 0.36,
                    "pregame_away_mid": 0.65 if away_strong else 0.35,
                    # Away dips down to 0.50 (strictly below 0.55 - 0.01 for drop_1000bps!)
                    "inplay_q1_q3_min_away_ask_low": 0.50 if away_strong else 0.30,
                    "inplay_q1_q3_min_home_ask_low": 0.30 if away_strong else 0.50,
                    "intermissions": [
                        {
                            "regime": "quarter_break",
                            "period": 1,
                            "score_diff": -6 if away_strong else 6,
                            "window_start_s": tip + 1800,
                            "window_end_s": tip + 2000,
                            "kalshi_live_candle_end_ts": tip + 1860,
                            "kalshi_away_bid": 0.52 if away_strong else 0.46,
                            "kalshi_away_ask": 0.54 if away_strong else 0.48,
                            "kalshi_away_mid": 0.53 if away_strong else 0.47,
                        }
                    ],
                    "features": {
                        "away_elo": 1620.0 if away_strong else 1420.0,
                        "home_elo": 1480.0 if away_strong else 1580.0,
                        "elo_diff": 140.0 if away_strong else -160.0,
                        "elo_away_prob": 0.68 if away_strong else 0.30,
                        "zero_fit_away_prob": 0.68 if away_strong else 0.30,
                        "away_games_played": 15,
                        "home_games_played": 15,
                        "season_margin_diff": 7.5 if away_strong else -7.5,
                        "last10_margin_diff": 8.0 if away_strong else -8.0,
                        "last10_win_pct_diff": 0.3 if away_strong else -0.3,
                        "away_rest_days": 2,
                        "home_rest_days": 2,
                        "rest_days_diff": 0,
                        "away_is_b2b": 0,
                        "home_is_b2b": 0,
                        "b2b_diff": 0,
                        "fatigue_4d_diff": 0,
                    },
                }
            )

        # Inject 1 PIT-violating row (pregame quote after T-180s) -> must be rejected
        bad = json.loads(json.dumps(rows[0]))
        bad["poly_slug"] = "nba-pit-bad"
        bad["pregame_candle_end_ts"] = bad["tipoff_utc_s"] - 30
        rows.append(bad)

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "pred_dip.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            rep = run_prediction_and_dip_study(p, min_train_games=20)
            self.assertEqual(rep["schema_version"], PREDICTION_DIP_REPORT_SCHEMA)
            self.assertEqual(rep["pit_violations"], 1)
            self.assertEqual(rep["total_games"], 60)
            self.assertEqual(rep["oos_games"], 40)
            self.assertEqual(len(rep["report_sha256"]), 64)
            self.assertEqual(rep["evaluation_status"], "evaluated")
            self.assertGreater(
                rep["trailing_dip_passive_limit_zero_fee_proxy"]["drop_1000bps"]["elo_fav_ge60"][
                    "trades"
                ],
                0,
            )

    def test_missing_q3_boundary_fails_closed_for_passive_minima(self) -> None:
        tip = 1_793_570_000

        def fake_fetch(url: str) -> dict:
            if "/events/" in url:
                return {
                    "markets": [
                        {
                            "ticker": "KXNBAGAME-26NOV01BOSORL-BOS",
                            "status": "finalized",
                            "result": "yes",
                            "settlement_ts": "2026-11-02T03:00:00Z",
                        },
                        {
                            "ticker": "KXNBAGAME-26NOV01BOSORL-ORL",
                            "status": "finalized",
                            "result": "no",
                            "settlement_ts": "2026-11-02T03:00:00Z",
                        },
                    ]
                }
            if "summary?event=" in url:
                # Empty plays => no verified Q3 boundary!
                return {"plays": []}
            return {
                "candlesticks": [
                    {
                        "end_period_ts": tip - 240,
                        "yes_bid": {"close_dollars": "0.6000", "high_dollars": "0.6000"},
                        "yes_ask": {"close_dollars": "0.6200", "low_dollars": "0.6200"},
                    },
                    {
                        "end_period_ts": tip + 7500,
                        "yes_bid": {"close_dollars": "0.4000", "high_dollars": "0.4500"},
                        "yes_ask": {"close_dollars": "0.4200", "low_dollars": "0.4000"},
                    },
                ]
            }

        row, err = _enrich_game_with_kalshi_and_intermissions(
            {
                "date_iso": "2026-11-01",
                "ev_id": "999",
                "away_team": "BOS",
                "home_team": "ORL",
                "winner_team": "BOS",
                "final_away_score": 110,
                "final_home_score": 100,
                "tipoff_utc_s": tip,
                "features": {},
            },
            dead_ball_buffer_secs=60,
            fetch_fn=fake_fetch,
        )
        self.assertIsNone(err)
        self.assertIsNotNone(row)
        assert row is not None
        self.assertIsNone(row["inplay_q1_q3_min_away_ask_low"])
        self.assertIsNone(row["inplay_q1_q3_min_home_ask_low"])

    def test_zero_oos_games_withholds_falsification_verdict(self) -> None:
        tip = 1_793_570_000
        single_row = {
            "schema_version": PREDICTION_DIP_ROW_SCHEMA,
            "data_fidelity": "KALSHI_1M_TOP_OF_BOOK_TRADE_THROUGH_PROXY_NO_L2_QUEUE",
            "date_iso": "2026-11-01",
            "poly_slug": "nba-bos-orl-2026-11-01",
            "kalshi_event_ticker": "KXNBAGAME-26NOV01BOSORL",
            "away_team": "BOS",
            "home_team": "ORL",
            "winner_team": "BOS",
            "final_away_score": 110,
            "final_home_score": 100,
            "tipoff_utc_s": tip,
            "settled_utc_ms": (tip + 10_800) * 1000,
            "pregame_candle_end_ts": tip - 240,
            "pregame_away_bid": 0.60,
            "pregame_away_ask": 0.62,
            "pregame_away_mid": 0.61,
            "inplay_q1_q3_min_away_ask_low": None,
            "inplay_q1_q3_min_home_ask_low": None,
            "intermissions": [],
            "features": {
                "elo_diff": 50.0,
                "zero_fit_away_prob": 0.55,
                "season_margin_diff": 2.0,
                "last10_margin_diff": 2.0,
                "rest_days_diff": 0,
                "b2b_diff": 0,
            },
        }
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "single.jsonl"
            p.write_text(json.dumps(single_row) + "\n", encoding="utf-8")
            rep = run_prediction_and_dip_study(p, min_train_games=80)
            self.assertEqual(rep["oos_games"], 0)
            self.assertEqual(rep["evaluation_status"], "insufficient_oos_evidence")
            self.assertIsNone(rep["falsified"])


if __name__ == "__main__":
    unittest.main()
