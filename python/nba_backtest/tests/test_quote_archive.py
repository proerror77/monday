"""Synthetic fixtures for the isolated archive, with no live service access."""

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.quote_archive import frame_at, quote_rows, seal
from python.nba_backtest.spec import SPEC_VERSION, sha256_jcs_value

DAY = 86_400_000


def game():
    return dict(
        poly_slug="nba-chi-atl", clock_window="in_play_live",
        poly_accepting_orders=True, poly_venue_settled=False,
        away_team="CHI", home_team="ATL",
        away_report=dict(team="CHI", token_id="1", poly_best_bid=.3, poly_best_ask=.5,
                         kalshi_mid=.39, sportsbook_prob=.38, recommended_usd=99),
        home_report=dict(team="ATL", token_id="2", poly_best_bid=.7, poly_best_ask=None),
    )


def frame(ts, games, prev=None, error=None):
    body = dict(spec_version=SPEC_VERSION, captured_utc_ms=ts, games=games,
                prev_frame_sha256=prev["frame_sha256"] if prev else "0" * 64)
    if error:
        body["acquisition_error"] = error
    return dict(body, frame_sha256=sha256_jcs_value(body))


class TestQuotes(unittest.TestCase):
    def test_quotes_preserve_gaps_and_exclude_account_fields(self):
        a, b = quote_rows(frame(1, [game()]), 1)
        self.assertEqual(a["market_ref"], "src:market:polymarket:nba-chi-atl:CHI")
        self.assertEqual((a["mid"], a["kalshi_mid"], a["sportsbook_prob"]), (.4, .39, .38))
        self.assertNotIn("recommended_usd", a)
        self.assertIsNone(b["mid"])
        self.assertEqual(quote_rows(frame(1, []), 1)[0]["status"], "empty")
        failed = quote_rows(frame(1, [], error="upstream connection details"), 1)
        self.assertEqual(failed[0]["status"], "acquisition_error")
        self.assertNotIn("upstream", str(failed))

    def test_duplicate_markets_preserve_both_quotes_and_flag_each(self):
        extra = game()
        extra["away_report"]["poly_best_bid"] = .1
        rows = quote_rows(frame(1, [game(), extra]), 1)
        self.assertEqual([r["bid"] for r in rows], [.3, .7, .1, .7])
        self.assertTrue(all(r["status"] == "ambiguous_market" for r in rows))

    def test_reject_invalid_values_and_wrong_team(self):
        for key, val in [("team", "X"), ("poly_best_bid", False), ("kalshi_mid", 1.1)]:
            g = game()
            g["away_report"][key] = val
            with self.subTest(key=key), self.assertRaises(ValueError):
                quote_rows(frame(1, [g]), 1)


@unittest.skipUnless(importlib.util.find_spec("duckdb"), "Run with the offline DuckDB environment")
class TestParquet(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.source = Path(tmp.name) / "snapshots.jsonl"
        self.root = Path(tmp.name) / "quotes"

    def write(self, *frames):
        self.source.write_text("".join(json.dumps(f) + "\n" for f in frames), encoding="utf-8")

    def test_cross_day_boundary_and_gaps_never_forward_fill(self):
        f1 = frame(DAY - 5, [game()])
        f2 = frame(DAY + 3, [], f1, error="unavailable")
        f3 = frame(DAY + 6, [], f2)
        f4 = frame(DAY + 7, [game(), game()], f3)
        f5 = frame(DAY + 9, [game()], f4)
        self.write(f1, f2, f3, f4, f5)
        path = seal(self.source, self.root, f4["frame_sha256"])
        self.assertEqual(seal(self.source, self.root, f4["frame_sha256"]), path)
        receipt = json.loads(path.read_bytes())
        self.assertEqual(receipt["frame_count"], 4)
        self.assertEqual(len(receipt["parts"]), 2)
        self.assertEqual(receipt["parts"][-1]["ambiguous_rows"], 4)
        first = frame_at(path, DAY, 5)
        self.assertEqual(first["frame_sha256"], f1["frame_sha256"])
        self.assertEqual(len(first["quotes"]), 2)
        for offset, status in [(3, "acquisition_error"), (6, "empty"), (7, "ambiguous_market")]:
            result = frame_at(path, DAY + offset, 20)
            self.assertEqual(result["status"], status)
            self.assertEqual(result["quotes"], [])
        for time, ttl in [(DAY - 6, 500), (DAY, 4), (DAY + 9, 500)]:
            with self.subTest(time=time), self.assertRaises(ValueError):
                frame_at(path, time, ttl)

    def test_equal_timestamps_use_chain_order_and_file_tampering_fails(self):
        first = frame(DAY, [game()])
        second = frame(DAY, [], first)
        self.write(first, second)
        path = seal(self.source, self.root, second["frame_sha256"])
        self.assertEqual(frame_at(path, DAY, 0)["frame_sha256"], second["frame_sha256"])
        part = next(self.root.glob("*/*.parquet"))
        part.write_bytes(b"broken")
        with self.assertRaisesRegex(ValueError, "partition"):
            frame_at(path, DAY, 0)
        with self.assertRaisesRegex(ValueError, "Conflicting"):
            seal(self.source, self.root, second["frame_sha256"])
        path.write_bytes(b"{}")
        with self.assertRaisesRegex(ValueError, "manifest"):
            frame_at(path, DAY, 0)

    def test_absent_watermark_corruption_and_clock_regression_leave_no_commit(self):
        a = frame(DAY, [game()])
        b = frame(DAY*2, [game()], a)
        for end in (b, dict(b, games=[]), frame(DAY-1, [], a), frame(DAY*2, [])):
            self.write(a, end)
            with self.assertRaises(ValueError):
                seal(self.source, self.root, "9"*64)
            self.assertFalse(list(self.root.iterdir()))
