"""Unit tests for strict-PIT NBA Q3->Q4 Ontology subgraph extractor and walk-forward study."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.q4_ontology_study import (
    Q4_ONTOLOGY_FEATURE_KEYS,
    Q4_ONTOLOGY_ROW_SCHEMA,
    compute_strict_pit_q4_team_profiles,
    extract_q3_end_player_and_game_subgraph,
    parse_espn_play_clock_secs,
    predict_q4_away_win_prob,
    run_q4_ontology_study,
)


class TestQ4OntologyStudy(unittest.TestCase):
    def test_parse_espn_play_clock_secs(self) -> None:
        self.assertAlmostEqual(parse_espn_play_clock_secs("8:08"), 488.0)  # type: ignore[arg-type]
        self.assertAlmostEqual(parse_espn_play_clock_secs("10.5"), 10.5)  # type: ignore[arg-type]
        self.assertAlmostEqual(parse_espn_play_clock_secs("0.0"), 0.0)  # type: ignore[arg-type]
        self.assertIsNone(parse_espn_play_clock_secs(None))
        self.assertIsNone(parse_espn_play_clock_secs("bad"))

    def test_day_batch_pit_q4_profiles_prevent_same_day_leakage(self) -> None:
        games = [
            {
                "date_iso": "2026-11-01",
                "ev_id": "1",
                "away_team": "BOS",
                "home_team": "NYK",
                "winner_team": "BOS",
                "final_away_score": 115,
                "final_home_score": 105,
                "away_quarters": {1: 25, 2: 25, 3: 25, 4: 40},
                "home_quarters": {1: 30, 2: 25, 3: 25, 4: 25},
                "tipoff_utc_s": 1700000000,
            },
            {
                "date_iso": "2026-11-01",
                "ev_id": "2",
                "away_team": "LAL",
                "home_team": "BOS",
                "winner_team": "BOS",
                "final_away_score": 98,
                "final_home_score": 104,
                "away_quarters": {1: 24, 2: 24, 3: 25, 4: 25},
                "home_quarters": {1: 24, 2: 24, 3: 24, 4: 32},
                "tipoff_utc_s": 1700009000,
            },
            {
                "date_iso": "2026-11-02",
                "ev_id": "3",
                "away_team": "BOS",
                "home_team": "MIA",
                "winner_team": "BOS",
                "final_away_score": 110,
                "final_home_score": 100,
                "away_quarters": {1: 25, 2: 25, 3: 30, 4: 30},
                "home_quarters": {1: 25, 2: 25, 3: 25, 4: 25},
                "tipoff_utc_s": 1700086400,
            },
        ]
        out = compute_strict_pit_q4_team_profiles(games)
        self.assertEqual(out[0]["team_pit"]["away_q4_margin_shrunk"], 0.0)
        self.assertEqual(out[1]["team_pit"]["home_q4_margin_shrunk"], 0.0)
        self.assertGreater(out[2]["team_pit"]["away_q4_margin_shrunk"], 2.0)
        self.assertGreater(out[2]["team_pit"]["away_q3_trail_comeback_rate"], 0.22)
        self.assertEqual(out[2]["team_pit"]["away_is_b2b"], 1)

    def test_extract_q3_subgraph_separates_tactical_rest_from_missing_star_shock(self) -> None:
        plays = []
        for idx in range(50):
            plays.append(
                {
                    "period": {"number": 1 if idx < 25 else 2},
                    "clock": {"displayValue": "6:00"},
                    "team": {"id": "1"},
                    "participants": [{"athlete": {"id": "A_STAR"}}],
                    "type": {"text": "Jump Shot"},
                    "text": "A_STAR misses three point jumper",
                    "shootingPlay": True,
                    "scoringPlay": False,
                    "pointsAttempted": 3,
                    "awayScore": 45,
                    "homeScore": 50,
                    "wallclock": "2026-12-01T01:00:00Z",
                }
            )
            plays.append(
                {
                    "period": {"number": 1 if idx < 25 else 2},
                    "clock": {"displayValue": "5:45"},
                    "team": {"id": "2"},
                    "participants": [{"athlete": {"id": "H_STAR"}}],
                    "type": {"text": "Jump Shot"},
                    "text": "H_STAR makes three point jumper",
                    "shootingPlay": True,
                    "scoringPlay": idx < 30,
                    "pointsAttempted": 3,
                    "awayScore": 45,
                    "homeScore": 53,
                    "wallclock": "2026-12-01T01:00:10Z",
                }
            )

        # Away star plays in Q3 then takes tactical rest at 2:30 of Q3 in a 6-pt game
        plays.append(
            {
                "period": {"number": 3},
                "clock": {"displayValue": "7:15"},
                "team": {"id": "1"},
                "participants": [{"athlete": {"id": "A_STAR"}}],
                "type": {"text": "Jump Shot"},
                "text": "A_STAR makes 2pt",
                "shootingPlay": True,
                "scoringPlay": True,
                "pointsAttempted": 2,
                "awayScore": 70,
                "homeScore": 76,
                "wallclock": "2026-12-01T01:35:00Z",
            }
        )
        plays.append(
            {
                "period": {"number": 3},
                "clock": {"displayValue": "2:30"},
                "team": {"id": "1"},
                "participants": [
                    {"athlete": {"id": "A_BENCH"}},
                    {"athlete": {"id": "A_STAR"}},
                ],
                "type": {"text": "Substitution"},
                "text": "A_BENCH enters the game for A_STAR",
                "shootingPlay": False,
                "scoringPlay": False,
                "pointsAttempted": 0,
                "awayScore": 72,
                "homeScore": 78,
                "wallclock": "2026-12-01T01:42:00Z",
            }
        )

        # Home star NEVER appears in Q3 at all -> flagged as home_star_shock!
        summary = {
            "boxscore": {
                "teams": [
                    {"team": {"id": "1", "abbreviation": "BOS"}},
                    {"team": {"id": "2", "abbreviation": "NYK"}},
                ]
            },
            "plays": plays,
        }
        sub = extract_q3_end_player_and_game_subgraph(
            summary,
            away_team="BOS",
            home_team="NYK",
            q3_window_start_s=1796138000,
        )
        self.assertIsNotNone(sub)
        assert sub is not None
        self.assertEqual(sub["away_tactical_late_q3_rest"], 1)
        self.assertEqual(sub["away_star_shock"], 0)
        self.assertEqual(sub["home_star_shock"], 1)

    def test_walk_forward_study_and_artifact_export(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ds = Path(td) / "q4.jsonl"
            art = Path(td) / "q4_model.json"
            lines = []
            for idx in range(36):
                day = f"2026-11-{(idx // 2) + 1:02d}"
                tip = 1793500000 + idx * 43200
                strong_away = idx % 2 == 0
                feats = {k: (1.2 if strong_away else -1.2) for k in Q4_ONTOLOGY_FEATURE_KEYS}
                feats["q3_score_diff"] = -4.0 if strong_away else 4.0
                feats["away_star_shock"] = 0
                feats["home_star_shock"] = 0
                row = {
                    "schema_version": Q4_ONTOLOGY_ROW_SCHEMA,
                    "data_fidelity": "TEST",
                    "date_iso": day,
                    "poly_slug": f"nba-bos-nyk-{day}-{idx}",
                    "kalshi_event_ticker": f"KXNBAGAME-{idx}",
                    "away_team": "BOS",
                    "home_team": "NYK",
                    "winner_team": "BOS" if strong_away else "NYK",
                    "final_away_score": 108 if strong_away else 98,
                    "final_home_score": 102 if strong_away else 106,
                    "tipoff_utc_s": tip,
                    "settled_utc_ms": (tip + 9000) * 1000,
                    "pregame_candle_end_ts": tip - 240,
                    "pregame_away_bid": 0.58 if strong_away else 0.38,
                    "pregame_away_ask": 0.60 if strong_away else 0.40,
                    "pregame_away_mid": 0.59 if strong_away else 0.39,
                    "q3_window_start_s": tip + 5400,
                    "q3_window_end_s": tip + 5580,
                    "q3_candle_end_ts": tip + 5460,
                    "q3_away_bid": 0.42 if strong_away else 0.56,
                    "q3_away_ask": 0.44 if strong_away else 0.58,
                    "q3_away_mid": 0.43 if strong_away else 0.57,
                    "q3_deadball_min_away_ask_low": 0.40 if strong_away else 0.55,
                    "q3_deadball_min_home_ask_low": 0.55 if strong_away else 0.40,
                    "features": feats,
                }
                lines.append(json.dumps(row))
            ds.write_text("\n".join(lines) + "\n", encoding="utf-8")

            report = run_q4_ontology_study(ds, min_train_games=12, artifact_out_path=art)
            self.assertEqual(report["pit_violations"], 0)
            self.assertGreater(report["oos_games"], 15)
            self.assertTrue(report["ontology_beats_market_brier_oos"])
            self.assertTrue(art.exists())
            art_doc = json.loads(art.read_text(encoding="utf-8"))
            self.assertEqual(len(art_doc["artifact_sha256"]), 64)
            means = {k: 0.0 for k in Q4_ONTOLOGY_FEATURE_KEYS}
            stds = {k: 1.0 for k in Q4_ONTOLOGY_FEATURE_KEYS}
            weights = [0.1 for _ in Q4_ONTOLOGY_FEATURE_KEYS]
            _, a_veto, h_veto = predict_q4_away_win_prob(
                {**{k: 1.0 for k in Q4_ONTOLOGY_FEATURE_KEYS}, "away_star_shock": 1, "home_star_shock": 0},
                0.45,
                feat_keys=Q4_ONTOLOGY_FEATURE_KEYS,
                means=means,
                stds=stds,
                weights=weights,
            )
            self.assertTrue(a_veto)
            self.assertFalse(h_veto)

    def test_post_placement_complete_candles_and_first_seen_usage_tiebreak_match_rust(self) -> None:
        from python.nba_backtest.q4_ontology_study import _enrich_game_q3_dead_ball

        # 1. Equal-usage B, C, A tie-break selects B & C by first-seen order -> C absent in Q3 yields away_star_shock == 1
        tie_plays = []
        for ath in ("B", "C", "A"):
            for _ in range(3):
                tie_plays.append(
                    {
                        "period": {"number": 1},
                        "clock": {"displayValue": "8:00"},
                        "team": {"id": "1"},
                        "participants": [{"athlete": {"id": ath}}],
                        "type": {"text": "Jump Shot"},
                        "text": "shot",
                        "shootingPlay": True,
                        "scoringPlay": False,
                        "pointsAttempted": 2,
                        "awayScore": 50,
                        "homeScore": 50,
                    }
                )
        for _ in range(90):
            tie_plays.append(
                {
                    "period": {"number": 2},
                    "clock": {"displayValue": "4:00"},
                    "team": {"id": "2"},
                    "participants": [{"athlete": {"id": "H1"}}],
                    "type": {"text": "Jump Shot"},
                    "text": "shot",
                    "shootingPlay": True,
                    "scoringPlay": False,
                    "pointsAttempted": 2,
                    "awayScore": 50,
                    "homeScore": 52,
                }
            )
        for ath in ("A", "B"):
            tie_plays.append(
                {
                    "period": {"number": 3},
                    "clock": {"displayValue": "5:00"},
                    "team": {"id": "1"},
                    "participants": [{"athlete": {"id": ath}}],
                    "type": {"text": "Jump Shot"},
                    "text": "shot",
                    "shootingPlay": True,
                    "scoringPlay": False,
                    "pointsAttempted": 2,
                    "awayScore": 70,
                    "homeScore": 74,
                }
            )
        tie_sub = extract_q3_end_player_and_game_subgraph(
            {
                "boxscore": {
                    "teams": [
                        {"team": {"id": "1", "abbreviation": "BOS"}},
                        {"team": {"id": "2", "abbreviation": "NYK"}},
                    ]
                },
                "plays": tie_plays,
            },
            away_team="BOS",
            home_team="NYK",
            q3_window_start_s=1_798_005_000,
        )
        self.assertIsNotNone(tie_sub)
        assert tie_sub is not None
        self.assertEqual(tie_sub["away_star_shock"], 1)

        # Adding a Q3 made shot where "C" is the assister (`participants[1]`) counts "C" as on-court in Q3 (`away_star_shock == 0`)
        assist_plays = list(tie_plays) + [
            {
                "period": {"number": 3},
                "clock": {"displayValue": "3:00"},
                "team": {"id": "1"},
                "participants": [{"athlete": {"id": "B"}}, {"athlete": {"id": "C"}}],
                "type": {"text": "Jump Shot"},
                "text": "B makes 2pt (C assists)",
                "shootingPlay": True,
                "scoringPlay": True,
                "pointsAttempted": 2,
                "awayScore": 72,
                "homeScore": 74,
            }
        ]
        assist_sub = extract_q3_end_player_and_game_subgraph(
            {
                "boxscore": {
                    "teams": [
                        {"team": {"id": "1", "abbreviation": "BOS"}},
                        {"team": {"id": "2", "abbreviation": "NYK"}},
                    ]
                },
                "plays": assist_plays,
            },
            away_team="BOS",
            home_team="NYK",
            q3_window_start_s=1_798_005_000,
        )
        assert assist_sub is not None
        self.assertEqual(assist_sub["away_star_shock"], 0)

        # 2. Pre-placement intra-minute low ask on the `q3_ts` bar MUST NOT be included in dead_ball_ask_lows
        win_start = 1_798_005_000
        q3_ts = 1_798_005_020  # bar spans [win_start - 40, q3_ts] -> intra-minute low happened prior to close `q3_ts`
        next_complete_bar_ts = q3_ts + 60
        stub_plays = list(tie_plays) + [
            {
                "period": {"number": 3},
                "clock": {"displayValue": "0.0"},
                "wallclock": "2026-12-21T05:49:45Z",  # 1797832185 -> we align game timestamps below
                "type": {"text": "End Period"},
                "text": "End of the 3rd Quarter",
                "awayScore": 70,
                "homeScore": 74,
            },
            {
                "period": {"number": 4},
                "clock": {"displayValue": "12:00"},
                "wallclock": "2026-12-21T05:53:05Z",  # +200s quarter break
                "type": {"text": "Jump Ball"},
                "text": "Start of the 4th Quarter",
                "awayScore": 70,
                "homeScore": 74,
            },
        ]
        # 2026-12-21T05:49:45Z == 1797832185; dead_ball_buffer_secs=15 => win_start_s=1797832200, win_end_s=1797832370
        ws = 1_797_832_200
        first_q3_bar = ws + 20  # 1797832220: close bid=0.42, close ask=0.44, pre-close low ask=0.30
        post_bar = first_q3_bar + 60  # 1797832280: entirely post-placement (1797832220..1797832280), low ask=0.50

        def fake_fetch(url: str) -> dict:
            if "/events/" in url:
                return {
                    "markets": [
                        {
                            "ticker": "KXNBAGAME-26DEC21BOSNYK-BOS",
                            "status": "finalized",
                            "result": "yes",
                            "settlement_ts": "2026-12-21T07:00:00Z",
                        },
                        {
                            "ticker": "KXNBAGAME-26DEC21BOSNYK-NYK",
                            "status": "finalized",
                            "result": "no",
                            "settlement_ts": "2026-12-21T07:00:00Z",
                        },
                    ]
                }
            if "summary?event=" in url:
                return {
                    "boxscore": {
                        "teams": [
                            {"team": {"id": "1", "abbreviation": "BOS"}},
                            {"team": {"id": "2", "abbreviation": "NYK"}},
                        ]
                    },
                    "plays": stub_plays,
                }
            return {
                "candlesticks": [
                    {
                        "end_period_ts": 1_797_824_000,
                        "yes_bid": {"close_dollars": "0.48", "high_dollars": "0.49"},
                        "yes_ask": {"close_dollars": "0.50", "low_dollars": "0.49"},
                    },
                    {
                        "end_period_ts": first_q3_bar,
                        "yes_bid": {"close_dollars": "0.42", "high_dollars": "0.60"},
                        "yes_ask": {"close_dollars": "0.44", "low_dollars": "0.30"},
                    },
                    {
                        "end_period_ts": post_bar,
                        "yes_bid": {"close_dollars": "0.48", "high_dollars": "0.49"},
                        "yes_ask": {"close_dollars": "0.52", "low_dollars": "0.50"},
                    },
                ]
            }

        rec, err = _enrich_game_q3_dead_ball(
            {
                "date_iso": "2026-12-21",
                "away_team": "BOS",
                "home_team": "NYK",
                "winner_team": "BOS",
                "final_away_score": 108,
                "final_home_score": 104,
                "tipoff_utc_s": 1_797_825_000,
                "ev_id": "401000001",
                "team_pit": {k: 0.0 for k in Q4_ONTOLOGY_FEATURE_KEYS},
            },
            dead_ball_buffer_secs=15,
            fetch_fn=fake_fetch,
        )
        self.assertIsNone(err)
        assert rec is not None
        # Only `post_bar` (low ask 0.50) is eligible; pre-close low 0.30 on `first_q3_bar` is excluded!
        self.assertEqual(rec["q3_deadball_min_away_ask_low"], 0.50)
        _ = (win_start, q3_ts, next_complete_bar_ts)

    def test_zero_l2_lambda_with_constant_feature_and_settlement_isolated_inner_cv(self) -> None:
        from python.nba_backtest.q4_ontology_study import _standardize_and_fit_residual

        rows = []
        for idx in range(44):
            # Games 28..33 share day 2026-11-15 with overlapping late settlement timestamps
            day = f"2026-11-{(idx // 4) + 1:02d}"
            tip = 1_793_500_000 + (idx // 4) * 86_400 + (idx % 4) * 900
            strong_away = idx % 2 == 0
            feats = {k: (1.0 if strong_away else -1.0) for k in Q4_ONTOLOGY_FEATURE_KEYS}
            # Constant feature across all training rows (`std == 0` -> standardized `x_j == 0`, `diag_h == 0` at lambda=0)
            feats["opp_key_foul_4plus_diff"] = 0.0
            rows.append(
                {
                    "date_iso": day,
                    "away_team": "BOS",
                    "home_team": "NYK",
                    "winner_team": "BOS" if strong_away else "NYK",
                    "tipoff_utc_s": tip,
                    "q3_candle_end_ts": tip + 5400,
                    "settled_utc_ms": (tip + 10_800) * 1000,
                    "q3_away_mid": 0.44 if strong_away else 0.56,
                    "features": feats,
                }
            )

        # 1. Zero L2 regularization (`l2_lambda=0.0`) handles zero-curvature constant feature cleanly
        means, stds, weights, chosen_zero, ok_zero = _standardize_and_fit_residual(
            rows, Q4_ONTOLOGY_FEATURE_KEYS, l2_lambda=0.0, non_negative=True
        )
        self.assertTrue(ok_zero)
        self.assertEqual(chosen_zero, 0.0)
        foul_idx = Q4_ONTOLOGY_FEATURE_KEYS.index("opp_key_foul_4plus_diff")
        self.assertEqual(weights[foul_idx], 0.0)
        _ = (means, stds)

        # 2. Negative `l2_lambda` is rejected explicitly
        with self.assertRaises(ValueError):
            _standardize_and_fit_residual(
                rows, Q4_ONTOLOGY_FEATURE_KEYS, l2_lambda=-1.0, non_negative=True
            )

        # 3. Auto-tuned inner CV (`l2_lambda=None`) isolates inner train settlement strictly before validation decision time
        _, _, _, chosen_cv, ok_cv = _standardize_and_fit_residual(
            rows, Q4_ONTOLOGY_FEATURE_KEYS, l2_lambda=None, non_negative=True
        )
        self.assertTrue(ok_cv)
        self.assertGreater(chosen_cv, 0.0)


if __name__ == "__main__":
    unittest.main()
