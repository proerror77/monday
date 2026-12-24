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


if __name__ == "__main__":
    unittest.main()
