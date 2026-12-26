"""Unit tests for Cross-Season (2025-26 -> 2026-27) Ridge RAPM + Official Injury PDF study."""

from __future__ import annotations

import datetime as dt
import json
import tempfile
import unittest
from pathlib import Path
from zoneinfo import ZoneInfo

from python.nba_backtest.cross_season_study import (
    CROSS_SEASON_REPORT_SCHEMA,
    CROSS_SEASON_ROW_SCHEMA,
    RAPM_PLAYER_TABLE_SCHEMA,
    CrossSeasonInjuryReportCache,
    export_cross_season_rapm_player_table,
    fit_boxscore_prior_ridge_rapm,
    run_cross_season_rapm_study,
)
from python.nba_backtest.spec import sha256_jcs_value
from python.nba_backtest.tests.test_player_injury_study import _make_synthetic_nba_injury_pdf


class CrossSeasonRapmStudyTests(unittest.TestCase):
    def test_ridge_rapm_recovers_star_impact_controlling_for_teammates(self) -> None:
        # Star A always plays for the winning side (+12 margin); weak player B always plays on losing side
        stints = []
        for i in range(40):
            if i % 2 == 0:
                stints.append(
                    {
                        "weight": 1.0,
                        "margin_away": 12.0,
                        "player_weights": {"star_a": 0.75, "avg_1": 0.75, "weak_b": -0.75, "avg_2": -0.75},
                    }
                )
            else:
                stints.append(
                    {
                        "weight": 1.0,
                        "margin_away": -12.0,
                        "player_weights": {"weak_b": 0.75, "avg_2": 0.75, "star_a": -0.75, "avg_1": -0.75},
                    }
                )
        box = {
            "star_a": {"total_min": 1400.0, "total_gmsc": 900.0},
            "avg_1": {"total_min": 1400.0, "total_gmsc": 380.0},
            "avg_2": {"total_min": 1400.0, "total_gmsc": 380.0},
            "weak_b": {"total_min": 1400.0, "total_gmsc": 180.0},
        }
        rapm, intercept = fit_boxscore_prior_ridge_rapm(stints, box, ridge_lambda=15.0)
        self.assertGreater(rapm["star_a"], rapm["avg_1"] + 3.0)
        self.assertGreater(rapm["avg_2"], rapm["weak_b"] + 1.5)
        self.assertAlmostEqual(intercept, 0.0, places=1)

    def test_cross_season_pdf_cache_supports_legacy_pre_dec2025_url_format(self) -> None:
        pdf_bytes = _make_synthetic_nba_injury_pdf(
            "Injury Report: 11/15/25 05:00 PM",
            [("11/15/2025", "BOS@NYK", "Boston Celtics", "Tatum, Jayson", "Out", "Injury - Knee")],
        )
        seen_urls: list[str] = []

        def fake_fetch(url: str) -> bytes | None:
            seen_urls.append(url)
            if url.endswith("2025-11-15_05PM.pdf"):
                return pdf_bytes
            return None

        cache = CrossSeasonInjuryReportCache(fetch_pdf_fn=fake_fetch)
        tip = int(dt.datetime(2025, 11, 15, 19, 0, tzinfo=ZoneInfo("America/New_York")).timestamp())
        res = cache.find_latest_strict_pit_report(
            tipoff_utc_s=tip, away_team="BOS", home_team="NYK", min_lead_secs=900
        )
        self.assertIsNotNone(res)
        assert res is not None
        self.assertTrue(any(u.endswith("2025-11-15_05PM.pdf") for u in seen_urls))
        self.assertEqual(res["rows"][0]["player_norm"], "jayson tatum")

        # PDF containing only NEXT day's rematch (11/16/2025) must be rejected for 11/15/2025 tipoff
        wrong_date_pdf = _make_synthetic_nba_injury_pdf(
            "Injury Report: 11/15/25 05:00 PM",
            [("11/16/2025", "BOS@NYK", "Boston Celtics", "Tatum, Jayson", "Out", "Injury - Knee")],
        )
        cache_wrong = CrossSeasonInjuryReportCache(
            fetch_pdf_fn=lambda u: wrong_date_pdf if u.endswith("2025-11-15_05PM.pdf") else None
        )
        self.assertIsNone(
            cache_wrong.find_latest_strict_pit_report(
                tipoff_utc_s=tip, away_team="BOS", home_team="NYK", min_lead_secs=900
            )
        )

    def test_run_cross_season_study_enforces_pit_and_paired_control(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "xs.jsonl"
            rows = []
            # 12 prior-season training rows (2025-26)
            base_prior = 1763251200
            for i in range(12):
                day = (dt.date(2025, 11, 20) + dt.timedelta(days=i)).isoformat()
                tip = base_prior + i * 86400
                away_strong = i % 2 == 0
                rows.append(
                    {
                        "schema_version": CROSS_SEASON_ROW_SCHEMA,
                        "row_role": "prior_season_train",
                        "season": "2025-26",
                        "date_iso": day,
                        "poly_slug": f"nba-bos-nyk-{day}",
                        "away_team": "BOS",
                        "home_team": "NYK",
                        "winner_team": "BOS" if away_strong else "NYK",
                        "final_away_score": 114 if away_strong else 98,
                        "final_home_score": 98 if away_strong else 114,
                        "tipoff_utc_s": tip,
                        "settled_utc_ms": (tip + 10800) * 1000,
                        "injury_pdf_pretip": {"published_utc_s": tip - 1800, "not_yet_submitted_away": False, "not_yet_submitted_home": False, "listed_rows": 2},
                        "cross_season_features": {
                            "elo_diff": 80.0 if away_strong else -80.0,
                            "season_margin_diff": 6.0 if away_strong else -6.0,
                            "last10_margin_diff": 5.0 if away_strong else -5.0,
                            "rest_days_diff": 1 if away_strong else -1,
                            "b2b_diff": 0,
                            "available_roster_rapm_diff": 6.0 if away_strong else -6.0,
                            "net_missing_rapm_diff": 2.0 if away_strong else -2.0,
                            "net_newly_missing_rapm_diff": 1.0 if away_strong else -1.0,
                            "net_returning_rapm_diff": 0.0,
                        },
                    }
                )

            # 6 current-season eval rows (2026-27)
            base_cur = 1793577600
            for i in range(6):
                day = (dt.date(2026, 11, 1) + dt.timedelta(days=i)).isoformat()
                tip = base_cur + i * 86400
                away_strong = i % 2 == 0
                xs_feats = {
                    "elo_diff": 70.0 if away_strong else -70.0,
                    "season_margin_diff": 5.0 if away_strong else -5.0,
                    "last10_margin_diff": 4.0 if away_strong else -4.0,
                    "rest_days_diff": 0,
                    "b2b_diff": 0,
                    "available_roster_rapm_diff": 5.0 if away_strong else -5.0,
                    "net_missing_rapm_diff": 1.5 if away_strong else -1.5,
                    "net_newly_missing_rapm_diff": 0.5 if away_strong else -0.5,
                    "net_returning_rapm_diff": 0.0,
                }
                rows.append(
                    {
                        "schema_version": CROSS_SEASON_ROW_SCHEMA,
                        "row_role": "oos_eval",
                        "season": "2026-27",
                        "date_iso": day,
                        "poly_slug": f"nba-bos-nyk-{day}",
                        "kalshi_event_ticker": f"KXNBAGAME-XS-{i}",
                        "away_team": "BOS",
                        "home_team": "NYK",
                        "winner_team": "BOS" if away_strong else "NYK",
                        "final_away_score": 112 if away_strong else 101,
                        "final_home_score": 101 if away_strong else 112,
                        "tipoff_utc_s": tip,
                        "settled_utc_ms": (tip + 10800) * 1000,
                        "kalshi_t3m": {"candle_end_ts": tip - 240, "away_bid": 0.54 if away_strong else 0.44, "away_ask": 0.56 if away_strong else 0.46, "away_mid": 0.55 if away_strong else 0.45},
                        "kalshi_t1h": {"candle_end_ts": tip - 3660, "away_bid": 0.53 if away_strong else 0.45, "away_ask": 0.55 if away_strong else 0.47, "away_mid": 0.54 if away_strong else 0.46},
                        "injury_pdf_pretip": {"published_utc_s": tip - 1800, "not_yet_submitted_away": False, "not_yet_submitted_home": False, "listed_rows": 2},
                        "injury_pdf_t1h": {"published_utc_s": tip - 5400},
                        "cross_season_features": xs_feats,
                        "cross_season_features_t1h": xs_feats,
                        "single_season_features": {
                            "elo_diff": 30.0 if away_strong else -30.0,
                            "season_margin_diff": 2.0 if away_strong else -2.0,
                            "last10_margin_diff": 2.0 if away_strong else -2.0,
                            "rest_days_diff": 0,
                            "b2b_diff": 0,
                            "available_roster_impact_diff": 2.0 if away_strong else -2.0,
                            "net_missing_impact_diff": 1.0 if away_strong else -1.0,
                            "net_newly_missing_diff": 0.5 if away_strong else -0.5,
                            "net_returning_diff": 0.0,
                        },
                    }
                )

            # Make eval row[3]'s T-3m quote sit at T-20m (-1200s) and prior eval row[2] settle at T-10m (-600s)
            # before row[3]'s tipoff: row[2] MUST NOT enter single-season training for row[3] because
            # settled_utc_ms (-600s) > actual quote candle_end_ts (-1200s)!
            eval_rows = [r for r in rows if r["row_role"] == "oos_eval"]
            eval_rows[3]["kalshi_t3m"]["candle_end_ts"] = eval_rows[3]["tipoff_utc_s"] - 1200
            eval_rows[2]["settled_utc_ms"] = (eval_rows[3]["tipoff_utc_s"] - 600) * 1000

            ds.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            rep = run_cross_season_rapm_study(
                ds, min_single_season_train=3, min_cross_season_train=8
            )
            self.assertEqual(rep["schema_version"], CROSS_SEASON_REPORT_SCHEMA)
            self.assertEqual(rep["prior_train_games"], 12)
            self.assertEqual(rep["full_oos_benchmark"]["oos_games"], 6)
            # Row[3] has only 2 prior eval games settled <= actual quote T-20m -> paired slice skips row[3] -> 2 games
            self.assertEqual(rep["paired_single_vs_cross_season_benchmark"]["oos_games"], 2)
            self.assertEqual(rep["pit_violations"], 0)
            self.assertEqual(rep["evaluation_status"], "evaluated")

    def test_export_cross_season_rapm_player_table_jcs_seal_and_trade_eviction(self) -> None:
        # Synthetic 2-game fixture: prior season + current season with a traded star
        def fake_fetch(url: str) -> dict:
            if "scoreboard?dates=20251101" in url:
                return {
                    "events": [
                        {
                            "id": "ev-prior-1",
                            "date": "2025-11-01T23:00Z",
                            "season": {"type": 2},
                            "competitions": [
                                {
                                    "status": {"type": {"state": "post", "completed": True}},
                                    "competitors": [
                                        {"homeAway": "away", "team": {"abbreviation": "DAL"}, "score": "118"},
                                        {"homeAway": "home", "team": {"abbreviation": "BOS"}, "score": "104"},
                                    ],
                                }
                            ],
                        }
                    ]
                }
            if "scoreboard?dates=20261101" in url:
                return {
                    "events": [
                        {
                            "id": "ev-cur-1",
                            "date": "2026-11-01T23:00Z",
                            "season": {"type": 2},
                            "competitions": [
                                {
                                    "status": {"type": {"state": "post", "completed": True}},
                                    "competitors": [
                                        {"homeAway": "away", "team": {"abbreviation": "LAL"}, "score": "120"},
                                        {"homeAway": "home", "team": {"abbreviation": "BOS"}, "score": "105"},
                                    ],
                                }
                            ],
                        }
                    ]
                }
            if "summary?event=ev-prior-1" in url:
                return {
                    "boxscore": {
                        "players": [
                            {
                                "team": {"abbreviation": "DAL"},
                                "statistics": [
                                    {
                                        "labels": ["MIN", "FG", "FT", "OREB", "DREB", "AST", "STL", "BLK", "PF", "TO", "+/-", "PTS"],
                                        "athletes": [
                                            {"athlete": {"displayName": "Luka Dončić"}, "starter": True, "stats": ["36", "12-20", "8-9", "1", "8", "10", "2", "0", "2", "3", "+16", "34"]},
                                            {"athlete": {"displayName": "Role Player A"}, "starter": False, "stats": ["24", "3-8", "0-0", "0", "2", "1", "0", "0", "2", "1", "+2", "7"]},
                                        ],
                                    }
                                ],
                            },
                            {
                                "team": {"abbreviation": "BOS"},
                                "statistics": [
                                    {
                                        "labels": ["MIN", "FG", "FT", "OREB", "DREB", "AST", "STL", "BLK", "PF", "TO", "+/-", "PTS"],
                                        "athletes": [
                                            {"athlete": {"displayName": "Jayson Tatum"}, "starter": True, "stats": ["35", "9-20", "5-6", "1", "7", "4", "1", "0", "2", "2", "-10", "25"]},
                                        ],
                                    }
                                ],
                            },
                        ]
                    }
                }
            if "summary?event=ev-cur-1" in url:
                return {
                    "boxscore": {
                        "players": [
                            {
                                "team": {"abbreviation": "LAL"},
                                "statistics": [
                                    {
                                        "labels": ["MIN", "FG", "FT", "OREB", "DREB", "AST", "STL", "BLK", "PF", "TO", "+/-", "PTS"],
                                        "athletes": [
                                            {"athlete": {"displayName": "Luka Dončić"}, "starter": True, "stats": ["38", "13-22", "6-7", "1", "9", "11", "2", "0", "2", "2", "+18", "36"]},
                                        ],
                                    }
                                ],
                            },
                            {
                                "team": {"abbreviation": "BOS"},
                                "statistics": [
                                    {
                                        "labels": ["MIN", "FG", "FT", "OREB", "DREB", "AST", "STL", "BLK", "PF", "TO", "+/-", "PTS"],
                                        "athletes": [
                                            {"athlete": {"displayName": "Jayson Tatum"}, "starter": True, "stats": ["36", "8-19", "4-5", "1", "6", "5", "1", "0", "3", "3", "-12", "22"]},
                                        ],
                                    }
                                ],
                            },
                        ]
                    }
                }
            return {"events": []}

        with tempfile.TemporaryDirectory() as td:
            out_file = Path(td) / "rapm_table.json"
            artifact = export_cross_season_rapm_player_table(
                "2025-11-01",
                "2025-11-01",
                "2026-11-01",
                "2026-11-01",
                out_file,
                max_workers=1,
                fetch_fn=fake_fetch,
            )
            self.assertEqual(artifact["schema_version"], RAPM_PLAYER_TABLE_SCHEMA)
            self.assertEqual(artifact["execution_mode"], "SHADOW_ONLY_ZERO_REAL_MONEY")
            self.assertTrue(out_file.exists())
            loaded = json.loads(out_file.read_text(encoding="utf-8"))
            digest = loaded.pop("artifact_sha256")
            self.assertEqual(digest, sha256_jcs_value(loaded))
            by_norm = {p["player_norm"]: p for p in artifact["players"]}
            self.assertIn("luka doncic", by_norm)
            # Traded player MUST reflect latest current team (LAL, not DAL)
            self.assertEqual(by_norm["luka doncic"]["team_abbr"], "LAL")
            self.assertGreater(by_norm["luka doncic"]["out_logit_shift"], 0.15)
            self.assertTrue(by_norm["luka doncic"]["typical_starter"])


if __name__ == "__main__":
    unittest.main()
