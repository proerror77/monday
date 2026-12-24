"""Unit tests for strict-PIT Player Impact + Official NBA Injury Report PDF study."""

from __future__ import annotations

import datetime as dt
import json
import tempfile
import unittest
import zlib
from pathlib import Path
from zoneinfo import ZoneInfo

from python.nba_backtest.player_injury_study import (
    PLAYER_INJURY_REPORT_SCHEMA,
    PLAYER_INJURY_ROW_SCHEMA,
    NbaInjuryReportCache,
    _fetch_pdf_bytes_https,
    extract_boxscore_player_stats,
    normalize_player_name,
    parse_nba_injury_pdf_bytes,
    run_player_injury_brier_study,
)


def _make_synthetic_nba_injury_pdf(header_str: str, rows: list[tuple[str, str, str, str, str, str]]) -> bytes:
    """Build a minimal valid FlateDecode PDF matching NBA Injury Report cell coordinates."""
    blocks = [
        f"BT 289.1 62.0 Td ({header_str}) Tj ET",
        "BT 23.1 115.2 Td (Game Date) Tj ET",
    ]
    y = 140.0
    for game_date, matchup, team, player, status, reason in rows:
        if game_date:
            blocks.append(f"BT 23.1 {y:.1f} Td ({game_date}) Tj ET")
        if matchup:
            blocks.append(f"BT 199.9 {y:.1f} Td ({matchup}) Tj ET")
        if team:
            blocks.append(f"BT 264.2 {y:.1f} Td ({team}) Tj ET")
        if player:
            blocks.append(f"BT 424.9 {y:.1f} Td ({player}) Tj ET")
        if status:
            blocks.append(f"BT 585.7 {y:.1f} Td ({status}) Tj ET")
        if reason:
            blocks.append(f"BT 670.0 {y:.1f} Td ({reason}) Tj ET")
        y += 14.0
    content = "\n".join(blocks).encode("latin1")
    comp = zlib.compress(content)
    return b"%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode >>\nstream\n" + comp + b"\nendstream\nendobj\n%%EOF\n"


class PlayerInjuryStudyTests(unittest.TestCase):
    def test_normalize_player_name_cross_source_matching(self) -> None:
        self.assertEqual(normalize_player_name("Dončić, Luka"), normalize_player_name("Luka Doncic"))
        self.assertEqual(normalize_player_name("Jackson Jr., Jaren"), normalize_player_name("Jaren Jackson Jr."))
        self.assertEqual(normalize_player_name("Payton II, Gary"), normalize_player_name("Gary Payton II"))
        self.assertEqual(normalize_player_name("Washington, P.J."), normalize_player_name("PJ Washington"))
        self.assertEqual(
            normalize_player_name("Gilgeous-Alexander, Shai"),
            normalize_player_name("Shai Gilgeous-Alexander"),
        )

    def test_pure_stdlib_nba_injury_pdf_parser_and_pit_gate(self) -> None:
        pdf_bytes = _make_synthetic_nba_injury_pdf(
            "Injury Report: 12/20/26 06:30 PM",
            [
                ("12/20/2026", "WAS@BKN", "Washington Wizards", "Davis, Anthony", "Out", "Injury/Illness - Calf"),
                ("", "", "", "Young, Trae", "Questionable", "Injury/Illness - Ankle"),
                ("", "", "Brooklyn Nets", "", "", "NOT YET SUBMITTED"),
            ],
        )
        parsed = parse_nba_injury_pdf_bytes(pdf_bytes)
        expected_ts = int(dt.datetime(2026, 12, 20, 18, 30, tzinfo=ZoneInfo("America/New_York")).timestamp())
        self.assertEqual(parsed["published_utc_s"], expected_ts)
        self.assertEqual(len(parsed["rows"]), 3)
        self.assertEqual(parsed["rows"][0]["away_team"], "WAS")
        self.assertEqual(parsed["rows"][0]["home_team"], "BKN")
        self.assertEqual(parsed["rows"][0]["player_norm"], "anthony davis")
        self.assertEqual(parsed["rows"][0]["status"], "Out")
        self.assertTrue(parsed["rows"][2]["not_yet_submitted"])

        # Strict PIT cache lookup must reject a report with NOT YET SUBMITTED or missing matchup
        tipoff_ts = int(dt.datetime(2026, 12, 20, 19, 0, tzinfo=ZoneInfo("America/New_York")).timestamp())
        complete_pdf = _make_synthetic_nba_injury_pdf(
            "Injury Report: 12/20/26 06:30 PM",
            [
                ("12/20/2026", "WAS@BKN", "Washington Wizards", "Davis, Anthony", "Out", "Injury/Illness - Calf"),
                ("", "", "Brooklyn Nets", "Thomas, Cam", "Probable", "Injury/Illness - Rest"),
            ],
        )
        late_pdf = _make_synthetic_nba_injury_pdf("Injury Report: 12/20/26 07:00 PM", [])

        def fake_fetch_nys(url: str) -> bytes | None:
            if "06_30PM" in url:
                return pdf_bytes  # BKN is NOT YET SUBMITTED
            if "07_00PM" in url:
                return late_pdf
            return None

        cache_nys = NbaInjuryReportCache(fetch_pdf_fn=fake_fetch_nys)
        self.assertIsNone(
            cache_nys.find_latest_strict_pit_report(
                tipoff_utc_s=tipoff_ts, away_team="WAS", home_team="BKN", min_lead_secs=900
            )
        )
        # Complete PDF passes and enforces published_utc_s <= tipoff - 900
        cache_ok = NbaInjuryReportCache(fetch_pdf_fn=lambda u: complete_pdf if "06_30PM" in u else None)
        res = cache_ok.find_latest_strict_pit_report(
            tipoff_utc_s=tipoff_ts, away_team="WAS", home_team="BKN", min_lead_secs=900
        )
        self.assertIsNotNone(res)
        assert res is not None
        self.assertEqual(res["published_utc_s"], expected_ts)
        self.assertLessEqual(res["published_utc_s"], tipoff_ts - 900)
        self.assertFalse(res["not_yet_submitted_home"])
        self.assertFalse(res["not_yet_submitted_away"])
        # Missing matchup in PDF must fail closed (None)
        self.assertIsNone(
            cache_ok.find_latest_strict_pit_report(
                tipoff_utc_s=tipoff_ts, away_team="BOS", home_team="NYK", min_lead_secs=900
            )
        )

    def test_extract_boxscore_player_stats_skips_dnp_and_computes_gmsc(self) -> None:
        summary = {
            "boxscore": {
                "players": [
                    {
                        "team": {"abbreviation": "WSH"},
                        "statistics": [
                            {
                                "labels": ["MIN", "PTS", "FG", "3PT", "FT", "REB", "AST", "TO", "STL", "BLK", "OREB", "DREB", "PF", "+/-"],
                                "athletes": [
                                    {
                                        "athlete": {"displayName": "Anthony Davis"},
                                        "starter": True,
                                        "didNotPlay": False,
                                        "stats": ["35", "23", "8-15", "0-1", "7-8", "9", "3", "1", "3", "3", "3", "6", "1", "-5"],
                                    },
                                    {
                                        "athlete": {"displayName": "Bench DNP"},
                                        "starter": False,
                                        "didNotPlay": True,
                                        "stats": [],
                                    },
                                ],
                            }
                        ],
                    }
                ]
            }
        }
        parsed = extract_boxscore_player_stats(summary)
        self.assertIn("WAS", parsed)
        self.assertEqual(len(parsed["WAS"]), 1)
        ad = parsed["WAS"][0]
        self.assertEqual(ad["player_norm"], "anthony davis")
        self.assertEqual(ad["minutes"], 35.0)
        self.assertEqual(ad["plus_minus"], -5)
        # Hollinger GmSc = 23 + 0.4*8 - 0.7*15 - 0.4*(8-7) + 0.7*3 + 0.3*6 + 3 + 0.7*3 + 0.7*3 - 0.4*1 - 1 = 25.0
        self.assertAlmostEqual(ad["gmsc"], 25.0, places=3)

    def test_run_player_injury_study_pit_rejection_and_withheld_verdict(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds = Path(tmp) / "tiny.jsonl"
            base_tip = 1793577600
            rows = []
            # Row 0: valid PIT row
            for i in range(6):
                day = (dt.date(2026, 11, 1) + dt.timedelta(days=i)).isoformat()
                tip = base_tip + i * 86400
                rows.append(
                    {
                        "schema_version": PLAYER_INJURY_ROW_SCHEMA,
                        "date_iso": day,
                        "poly_slug": f"nba-bos-nyk-{day}",
                        "kalshi_event_ticker": f"KXNBAGAME-TEST-{i}",
                        "away_team": "BOS",
                        "home_team": "NYK",
                        "winner_team": "BOS" if i % 2 == 0 else "NYK",
                        "final_away_score": 110 if i % 2 == 0 else 100,
                        "final_home_score": 100 if i % 2 == 0 else 110,
                        "tipoff_utc_s": tip,
                        "settled_utc_ms": (tip + 10800) * 1000,
                        "kalshi_t3m": {"candle_end_ts": tip - 240, "away_bid": 0.50, "away_ask": 0.52, "away_mid": 0.51},
                        "kalshi_t1h": {"candle_end_ts": tip - 3660, "away_bid": 0.49, "away_ask": 0.51, "away_mid": 0.50},
                        "kalshi_t4h": None,
                        "injury_pdf_pretip": {"pdf_date_iso": day, "pdf_slot": "06_30PM", "published_utc_s": tip - 1800, "lead_secs_before_tipoff": 1800, "not_yet_submitted_away": False, "not_yet_submitted_home": False, "listed_rows": 2},
                        "injury_pdf_t1h": {"pdf_date_iso": day, "pdf_slot": "05_30PM", "published_utc_s": tip - 5400, "lead_secs_before_tipoff": 5400},
                        "injury_pdf_early": None,
                        "features": {
                            "elo_diff": 20.0,
                            "season_margin_diff": 3.0,
                            "last10_margin_diff": 2.5,
                            "rest_days_diff": 0,
                            "b2b_diff": 0,
                            "available_roster_impact_diff": 5.0,
                            "net_missing_impact_diff": 2.0,
                            "net_newly_missing_diff": 1.0,
                            "net_returning_diff": 0.0,
                            "net_late_injury_shock_diff": 0.0,
                            "away_matched_injured": 1,
                            "home_matched_injured": 0,
                        },
                        "features_t1h": {
                            "elo_diff": 20.0,
                            "season_margin_diff": 3.0,
                            "last10_margin_diff": 2.5,
                            "rest_days_diff": 0,
                            "b2b_diff": 0,
                            "available_roster_impact_diff": 5.0,
                            "net_missing_impact_diff": 2.0,
                            "net_newly_missing_diff": 1.0,
                            "net_returning_diff": 0.0,
                            "net_late_injury_shock_diff": 0.0,
                        },
                    }
                )
            # Add 1 PIT-violating row (injury PDF published AFTER tipoff)
            bad = dict(rows[0])
            bad["poly_slug"] = "nba-bad-pit"
            bad["injury_pdf_pretip"] = {**rows[0]["injury_pdf_pretip"], "published_utc_s": base_tip + 60}
            rows.append(bad)
            # Add 1 stale/non-causal T-3m quote (T-2h quote with T-30m injury PDF)
            stale = dict(rows[0])
            stale["poly_slug"] = "nba-stale-t3m"
            stale["kalshi_t3m"] = {**rows[0]["kalshi_t3m"], "candle_end_ts": base_tip - 7200}
            rows.append(stale)
            # Add 1 incomplete/NOT YET SUBMITTED row -> must be skipped fail-closed
            nys_row = dict(rows[0])
            nys_row["poly_slug"] = "nba-nys"
            nys_row["injury_pdf_pretip"] = {**rows[0]["injury_pdf_pretip"], "not_yet_submitted_home": True}
            rows.append(nys_row)
            # Set row[2]'s settlement time to 30m BEFORE row[3]'s tipoff so it is known at T-3m
            # for row[3] but NOT YET known at T-1h for row[3] (strict per-horizon cutoff)
            rows[2]["settled_utc_ms"] = (rows[3]["tipoff_utc_s"] - 1800) * 1000
            ds.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")

            # With min_train_games=80 > 6 rows, oos_games == 0 -> falsified MUST be None
            rep_small = run_player_injury_brier_study(ds, min_train_games=80)
            self.assertEqual(rep_small["schema_version"], PLAYER_INJURY_REPORT_SCHEMA)
            self.assertEqual(rep_small["pit_violations"], 2)
            self.assertEqual(rep_small["incomplete_injury_rows_skipped"], 1)
            self.assertEqual(rep_small["oos_games"], 0)
            self.assertEqual(rep_small["evaluation_status"], "insufficient_oos_evidence")
            self.assertIsNone(rep_small["falsified"])

            # With min_train_games=3: row[3] has 3 prior games settled <= T-3m (so oos_games=3),
            # but only 2 settled <= T-1h (so row[3] MUST be excluded from T-1h -> oos_t1h_games=2!)
            rep_eval = run_player_injury_brier_study(ds, min_train_games=3)
            self.assertEqual(rep_eval["evaluation_status"], "evaluated")
            self.assertEqual(rep_eval["oos_games"], 3)
            self.assertEqual(rep_eval["oos_t1h_games"], 2)
            self.assertIsInstance(rep_eval["falsified"], bool)

    def test_pdf_fetcher_rejects_non_https_and_non_allowlisted_hosts(self) -> None:
        with self.assertRaises(ValueError):
            _fetch_pdf_bytes_https("file:///etc/passwd")
        with self.assertRaises(ValueError):
            _fetch_pdf_bytes_https("http://ak-static.cms.nba.com/referee/injury/a.pdf")
        with self.assertRaises(ValueError):
            _fetch_pdf_bytes_https("https://example.com/a.pdf")


if __name__ == "__main__":
    unittest.main()
