"""Unit tests for outer-loop NBA pre-game shock & halftime non-score alpha study."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.alpha_study import (
    ALPHA_DATASET_SCHEMA,
    ALPHA_REPORT_SCHEMA,
    _detect_pregame_shock,
    _evaluate_trade_list,
    _extract_first_half_nonscore_features,
    _fit_l2_logistic_residual,
    _logit,
    _sigmoid,
    run_outer_loop_alpha_study,
)


class TestAlphaStudy(unittest.TestCase):
    def test_extract_first_half_nonscore_features_is_strict_pit(self) -> None:
        summary = {
            "boxscore": {
                "teams": [
                    {"team": {"id": "1", "abbreviation": "BOS"}},
                    {"team": {"id": "2", "abbreviation": "ORL"}},
                ]
            },
            "plays": [
                # 40+ 1H plays: BOS shoots 4/5 from 3PT (lucky!), ORL shoots 0/5 from 3PT, BOS star gets 3 fouls
                *[
                    {
                        "period": {"number": 1},
                        "wallclock": "2026-11-01T23:10:00Z",
                        "team": {"id": "1"},
                        "shootingPlay": True,
                        "pointsAttempted": 3,
                        "scoringPlay": i < 4,
                        "type": {"text": "Jump Shot"},
                        "participants": [{"athlete": {"id": "bos_star"}}],
                    }
                    for i in range(5)
                ],
                *[
                    {
                        "period": {"number": 1},
                        "wallclock": "2026-11-01T23:12:00Z",
                        "team": {"id": "2"},
                        "shootingPlay": True,
                        "pointsAttempted": 3,
                        "scoringPlay": False,
                        "type": {"text": "Jump Shot"},
                        "participants": [{"athlete": {"id": "orl_star"}}],
                    }
                    for _ in range(5)
                ],
                *[
                    {
                        "period": {"number": 2},
                        "wallclock": "2026-11-01T23:40:00Z",
                        "team": {"id": "1"},
                        "shootingPlay": False,
                        "pointsAttempted": 0,
                        "scoringPlay": False,
                        "type": {"text": "Personal Foul"},
                        "participants": [{"athlete": {"id": "bos_star"}}],
                    }
                    for _ in range(3)
                ],
                # Technical foul must NOT count toward personal foul trouble
                {
                    "period": {"number": 2},
                    "wallclock": "2026-11-01T23:41:00Z",
                    "team": {"id": "2"},
                    "shootingPlay": False,
                    "pointsAttempted": 0,
                    "scoringPlay": False,
                    "type": {"text": "Technical Foul"},
                    "participants": [{"athlete": {"id": "orl_star"}}],
                },
                # Filler 1H plays to exceed minimum play threshold
                *[
                    {
                        "period": {"number": 2},
                        "wallclock": "2026-11-01T23:42:00Z",
                        "team": {"id": "2"},
                        "shootingPlay": True,
                        "pointsAttempted": 2,
                        "scoringPlay": True,
                        "type": {"text": "Layup"},
                        "participants": [{"athlete": {"id": "orl_star"}}],
                    }
                    for _ in range(35)
                ],
                # Q3 plays MUST be ignored strictly (zero second-half leakage!)
                *[
                    {
                        "period": {"number": 3},
                        "wallclock": "2026-11-02T00:10:00Z",
                        "team": {"id": "2"},
                        "shootingPlay": True,
                        "pointsAttempted": 3,
                        "scoringPlay": True,
                        "type": {"text": "Jump Shot"},
                        "participants": [{"athlete": {"id": "orl_star"}}],
                    }
                    for _ in range(10)
                ],
            ],
        }
        feats = _extract_first_half_nonscore_features(
            summary,
            away_team="BOS",
            home_team="ORL",
            halftime_window_start_s=1_793_577_000,
        )
        self.assertIsNotNone(feats)
        assert feats is not None
        self.assertEqual(feats["away_fg3a"], 5)
        self.assertEqual(feats["away_fg3m"], 4)
        self.assertEqual(feats["home_fg3a"], 5)
        self.assertEqual(feats["home_fg3m"], 0)
        self.assertGreater(feats["three_pt_luck_diff"], 11.0)
        self.assertEqual(feats["away_key_foul_trouble"], 1)
        self.assertEqual(feats["home_key_foul_trouble"], 0)
        self.assertEqual(feats["key_foul_trouble_diff"], 1)

    def test_detect_pregame_shock_enforces_cutoff_and_lag1m(self) -> None:
        tip = 1_793_570_000
        # Build 40 1-minute quotes starting at T-3h; inject a +600 bps shock at T-2h
        quotes = []
        mids = []
        t_base = tip - 3 * 3600
        for i in range(160):
            ts = t_base + i * 60
            mid = 0.50 if i < 60 else 0.57
            bid = round(mid - 0.005, 6)
            ask = round(mid + 0.005, 6)
            quotes.append((ts, bid, ask, mid))
            mids.append((ts, mid))
        sh = _detect_pregame_shock(quotes, mids, tipoff_ts=tip, min_shock_bps=400.0)
        self.assertIsNotNone(sh)
        assert sh is not None
        self.assertEqual(sh["shock_direction"], "away")
        self.assertAlmostEqual(sh["shock_delta_bps"], 700.0, places=2)
        self.assertEqual(sh["shock_ts"], t_base + 60 * 60)
        self.assertEqual(sh["lag1m_ts"], t_base + 61 * 60)

    def test_run_outer_loop_alpha_study_pit_rejection_and_chronological_oos(self) -> None:
        rows = []
        base_tip = 1_793_570_000
        for i in range(40):
            month = 11 if i < 30 else 12
            day = (i + 1) if i < 30 else (i - 29)
            date_iso = f"2026-{month:02d}-{day:02d}"
            tip = base_tip + i * 86_400
            away_won = (i % 2 == 0)
            rows.append(
                {
                    "schema_version": ALPHA_DATASET_SCHEMA,
                    "data_fidelity": "KALSHI_1M_TOP_OF_BOOK_NO_DEPTH",
                    "date_iso": date_iso,
                    "poly_slug": f"nba-bos-orl-{date_iso}-{i}",
                    "kalshi_event_ticker": f"KXNBAGAME-TEST-{i}",
                    "away_team": "BOS",
                    "home_team": "ORL",
                    "winner_team": "BOS" if away_won else "ORL",
                    "tipoff_utc_s": tip,
                    "settled_utc_ms": (tip + 10_800) * 1000,
                    "pregame_close_away_prob": 0.55,
                    "pregame_shock": {
                        "shock_ts": tip - 3600,
                        "shock_prev_ts": tip - 4500,
                        "shock_mins_before_tipoff": 60.0,
                        "shock_prev_away_mid": 0.48,
                        "shock_away_bid": 0.54,
                        "shock_away_ask": 0.55,
                        "shock_away_mid": 0.545,
                        "shock_spread_bps": 100.0,
                        "shock_delta_bps": 650.0,
                        "shock_abs_bps": 650.0,
                        "shock_direction": "away",
                        "lag1m_ts": tip - 3540,
                        "lag1m_away_bid": 0.54,
                        "lag1m_away_ask": 0.55,
                        "lag1m_away_mid": 0.545,
                        "post_15m_away_mid": 0.56,
                        "post_30m_away_mid": 0.56,
                        "post_60m_away_mid": None,
                        "close_t3m_ts": tip - 180,
                        "close_t3m_away_bid": 0.55,
                        "close_t3m_away_ask": 0.56,
                        "close_t3m_away_mid": 0.555,
                    },
                    "halftime": {
                        "window_start_s": tip + 3600,
                        "window_end_s": tip + 4200,
                        "next_play_wallclock_s": tip + 4500,
                        "away_score": 55,
                        "home_score": 50,
                        "score_diff": 5,
                        "kalshi_live_candle_end_ts": tip + 3660,
                        "kalshi_away_bid": 0.60,
                        "kalshi_away_ask": 0.61,
                        "kalshi_away_mid": 0.605,
                        "kalshi_spread_bps": 100.0,
                        "kalshi_post_5m_ts": tip + 4800,
                        "kalshi_post_5m_away_mid": 0.59,
                        "first_half_play_count": 210,
                        "away_fg3a": 20,
                        "away_fg3m": 10,
                        "home_fg3a": 20,
                        "home_fg3m": 5,
                        "away_fg2a": 25,
                        "away_fg2m": 12,
                        "home_fg2a": 25,
                        "home_fg2m": 12,
                        "away_fta": 10,
                        "away_ftm": 8,
                        "home_fta": 10,
                        "home_ftm": 8,
                        "away_tov": 6,
                        "home_tov": 6,
                        "tov_diff": 0,
                        "fga_diff": 0,
                        "away_3pt_luck_pts": 8.1,
                        "home_3pt_luck_pts": -6.9,
                        "three_pt_luck_diff": 15.0 if i % 2 == 1 else -15.0,
                        "away_fouls_3plus_players": 1,
                        "home_fouls_3plus_players": 0,
                        "away_key_foul_trouble": 1 if i % 2 == 1 else 0,
                        "home_key_foul_trouble": 0 if i % 2 == 1 else 1,
                        "key_foul_trouble_diff": 1 if i % 2 == 1 else -1,
                    },
                }
            )
        # Inject 1 PIT-violating row (shock after T-15m cutoff) -> must be rejected
        bad = json.loads(json.dumps(rows[0]))
        bad["poly_slug"] = "nba-pit-bad"
        bad["pregame_shock"]["shock_ts"] = bad["tipoff_utc_s"] - 60
        rows.append(bad)

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "alpha.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            rep = run_outer_loop_alpha_study(p)
            self.assertEqual(rep["schema_version"], ALPHA_REPORT_SCHEMA)
            self.assertEqual(rep["pit_violations"], 1)
            self.assertEqual(rep["total_games"], 40)
            self.assertEqual(len(rep["report_sha256"]), 64)
            self.assertEqual(
                rep["hypothesis_3b_halftime_nonscore"]["train_fitted_nonscore_residual_oos"][
                    "status"
                ],
                "evaluated",
            )

    def test_damped_newton_converges_under_large_offset_mismatch(self) -> None:
        x_rows = [[1.0, 0.0, 0.0, 0.0] for _ in range(20)]
        offsets = [_logit(0.9) for _ in range(20)]
        y_vals = [float(i % 2) for i in range(20)]
        weights, converged = _fit_l2_logistic_residual(x_rows, offsets, y_vals, l2_lambda=10.0)
        self.assertTrue(converged)
        pred = _sigmoid(_logit(0.9) + weights[0])
        self.assertAlmostEqual(pred, 0.5, places=2)

    def test_kelly_sizing_uses_true_fair_prob_without_inflating_small_edge(self) -> None:
        # ask=0.50 -> V2 fee=0.0125 -> eff=0.5125; fair=0.5135 -> edge=0.0010 -> stake ~= $1.54, NOT $15.38
        res = _evaluate_trade_list(
            [
                {
                    "poly_slug": "nba-kelly-small-edge",
                    "settled_utc_ms": 1_793_580_000_000,
                    "entry_ask": 0.50,
                    "fair_prob": 0.5135,
                    "won": True,
                }
            ],
            bankroll_usd=5_000.0,
            max_single_event_usd=500.0,
            fractional_kelly=0.15,
            fee_rate=0.05,
        )
        self.assertEqual(res["trades"], 1)
        # Winning stake ~$1.54 on ask=0.50 with 0.0125 fee => ~$1.50 profit (well below inflated $15 profit)
        self.assertGreater(res["realized_pnl_usd"], 1.0)
        self.assertLess(res["realized_pnl_usd"], 2.5)

    def test_same_night_overlapping_train_game_is_purged_from_oos_fit(self) -> None:
        rows = []
        base_tip = 1_793_570_000
        for i in range(40):
            date_iso = f"2026-11-{(i // 2) + 1:02d}"
            tip = base_tip + (i // 2) * 86_400 + (i % 2) * 600
            # Game index 23 (last train row) settles AFTER game index 24 (first OOS row) halftime!
            settle_ms = (tip + 10_800) * 1000
            if i == 23:
                settle_ms = (base_tip + (24 // 2) * 86_400 + 8_000) * 1000
            rows.append(
                {
                    "schema_version": ALPHA_DATASET_SCHEMA,
                    "data_fidelity": "KALSHI_1M_TOP_OF_BOOK_NO_DEPTH",
                    "date_iso": date_iso,
                    "poly_slug": f"nba-purge-{i:02d}",
                    "kalshi_event_ticker": f"KXNBAGAME-PURGE-{i}",
                    "away_team": "BOS",
                    "home_team": "ORL",
                    "winner_team": "BOS" if i % 2 == 0 else "ORL",
                    "tipoff_utc_s": tip,
                    "settled_utc_ms": settle_ms,
                    "pregame_close_away_prob": 0.50,
                    "pregame_shock": None,
                    "halftime": {
                        "window_start_s": tip + 3600,
                        "window_end_s": tip + 4200,
                        "next_play_wallclock_s": tip + 4500,
                        "away_score": 50,
                        "home_score": 50,
                        "score_diff": 0,
                        "kalshi_live_candle_end_ts": tip + 3660,
                        "kalshi_away_bid": 0.49,
                        "kalshi_away_ask": 0.50,
                        "kalshi_away_mid": 0.495,
                        "kalshi_spread_bps": 100.0,
                        "kalshi_post_5m_ts": None,
                        "kalshi_post_5m_away_mid": None,
                        "first_half_play_count": 200,
                        "away_fg3a": 15,
                        "away_fg3m": 5,
                        "home_fg3a": 15,
                        "home_fg3m": 5,
                        "away_fg2a": 25,
                        "away_fg2m": 12,
                        "home_fg2a": 25,
                        "home_fg2m": 12,
                        "away_fta": 10,
                        "away_ftm": 8,
                        "home_fta": 10,
                        "home_ftm": 8,
                        "away_tov": 6,
                        "home_tov": 6,
                        "tov_diff": 0,
                        "fga_diff": 0,
                        "away_3pt_luck_pts": 0.0,
                        "home_3pt_luck_pts": 0.0,
                        "three_pt_luck_diff": 0.0,
                        "away_fouls_3plus_players": 0,
                        "home_fouls_3plus_players": 0,
                        "away_key_foul_trouble": 0,
                        "home_key_foul_trouble": 0,
                        "key_foul_trouble_diff": 0,
                    },
                }
            )
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "purge.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            rep = run_outer_loop_alpha_study(p)
            oos_fit = rep["hypothesis_3b_halftime_nonscore"]["train_fitted_nonscore_residual_oos"]
            self.assertEqual(oos_fit["status"], "evaluated")
            self.assertGreaterEqual(oos_fit["purged_train_games"], 1)
            self.assertEqual(oos_fit["train_games"] + oos_fit["purged_train_games"], 24)


if __name__ == "__main__":
    unittest.main()
