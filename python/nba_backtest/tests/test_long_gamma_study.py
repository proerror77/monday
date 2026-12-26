"""Unit tests for NBA Long-Gamma volatility harvesting replay & score-margin strangle pricing."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.long_gamma_study import (
    NBA_L2_TAPE_SCHEMA,
    analytical_pin_corridor_prob,
    evaluate_nba_strangle_from_books,
    replay_l2_tape_long_gamma,
    solve_breakeven_sigma_pts,
)
from python.nba_backtest.spec import EXECUTION_MODE, sha256_jcs_value


def _mk_nba_frame(
    ts: int,
    prev_hash: str,
    *,
    phase: str,
    bb: float,
    ba: float,
    bid_sz: float = 100.0,
    ask_sz: float = 100.0,
) -> dict:
    body = {
        "schema_version": NBA_L2_TAPE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "date_iso": "2026-12-25",
        "captured_utc_ms": ts,
        "prev_frame_sha256": prev_hash,
        "games": [{
            "poly_slug": "nba-sas-nyk-2026-12-25",
            "away_team": "SAS",
            "home_team": "NYK",
            "phase": phase,
            "away_l2": {
                "best_bid": bb,
                "best_ask": ba,
                "mid_price": round(0.5 * (bb + ba), 4),
                "spread_bps": round((ba - bb) * 10_000.0, 2),
                "crossed": False,
                "bids": [{"price": bb, "size_shares": bid_sz}, {"price": round(bb - 0.01, 2), "size_shares": 200.0}],
                "asks": [{"price": ba, "size_shares": ask_sz}, {"price": round(ba + 0.01, 2), "size_shares": 200.0}],
            },
        }],
    }
    return {**body, "frame_sha256": sha256_jcs_value(body)}


class LongGammaStudyTests(unittest.TestCase):
    def test_strangle_is_strictly_long_vega_and_computes_exact_breakeven_sigma(self) -> None:
        p12 = analytical_pin_corridor_prob(0.60, 4.5, sigma_pts=12.5)
        p14 = analytical_pin_corridor_prob(0.60, 4.5, sigma_pts=14.0)
        p16 = analytical_pin_corridor_prob(0.60, 4.5, sigma_pts=16.0)
        # Higher scoring dispersion strictly reduces pin-corridor probability -> Long Gamma / Long Vega!
        self.assertGreater(p12, p14)
        self.assertGreater(p14, p16)

        rep = evaluate_nba_strangle_from_books(
            event_slug="nba-ind-uta-2026-12-26",
            underdog_team="Jazz",
            favorite_team="Pacers",
            underdog_ml_book={"best_bid": 0.41, "best_ask": 0.42, "mid": 0.415, "asks": [(0.42, 100.0)]},
            favorite_ml_mid=0.585,
            spread_line_abs=4.5,
            fav_spread_book={"best_bid": 0.44, "best_ask": 0.45, "mid": 0.445, "asks": [(0.45, 100.0)]},
            main_spread_abs=3.5,
            clip_shares=25.0,
        )
        self.assertGreater(rep["vega_bps_per_pt_sigma"], 0.0)
        self.assertEqual(rep["maker_strangle_cost"], 0.85)
        self.assertLessEqual(rep["maker_ev_sigma_14p0_bps"], rep["mid_ev_sigma_14p0_bps"])
        self.assertIsNotNone(rep["market_implied_sigma_pts"])
        self.assertTrue(rep["taker_fillable"])
        self.assertFalse(rep["executable"])
        be = solve_breakeven_sigma_pts(0.585, 4.5, 0.86, main_spread_mu=3.5)
        self.assertIsNotNone(be)
        self.assertAlmostEqual(1.0 - analytical_pin_corridor_prob(0.585, 4.5, be, main_spread_mu=3.5), 0.86, places=3)

    def test_l2_long_gamma_bracket_harvests_oscillation_and_outperforms_flat_hold(self) -> None:
        t0 = 1_798_200_000_000
        # Simulate oscillating close NBA game:
        # deadball @ 0.49/0.51 -> fills Maker buy @ 0.49 -> rallies to 0.58/0.60 (harvests +800bp TP @ 0.57!)
        # -> then drops back to 0.48/0.50 by end of tape (hold loses, Long-Gamma bracket wins +800bp!)
        frames = []
        prev = "0" * 64
        seq = [
            (0, "in_play_dead_ball_intermission", 0.49, 0.51, 100.0, 100.0),
            (10_000, "in_play_dead_ball_intermission", 0.48, 0.49, 100.0, 50.0),  # fills @ 0.49 (ask=0.49, sz=50>=25)
            (40_000, "in_play_live_active", 0.58, 0.60, 80.0, 100.0),  # harvests TP @ 0.57 (bid=0.58>=0.57, sz=80>=25)
            (90_000, "in_play_live_active", 0.48, 0.50, 100.0, 100.0),  # mean-reverts back down
        ]
        for dt_ms, ph, bb, ba, bsz, asz in seq:
            f = _mk_nba_frame(t0 + dt_ms, prev, phase=ph, bb=bb, ba=ba, bid_sz=bsz, ask_sz=asz)
            prev = f["frame_sha256"]
            frames.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tape = Path(tmp) / "l2_tape.jsonl"
            tape.write_text("\n".join(json.dumps(r) for r in frames) + "\n", encoding="utf-8")
            rep = replay_l2_tape_long_gamma(tape, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            self.assertEqual(rep["verified_frame_count"], 4)
            self.assertEqual(rep["inplay_games_count"], 1)
            prof = rep["game_volatility_profiles"][0]
            self.assertGreater(prof["path_len_pp"], 15.0)
            self.assertGreaterEqual(prof["swings_8pp"], 2)

            db_row = next(r for r in rep["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(db_row["entries_filled"], 1)
            self.assertEqual(db_row["tp_harvests"], 1)
            self.assertEqual(db_row["mean_pnl_bps_per_fill"], 800.0)
            self.assertLess(db_row["buy_and_hold_control_mean_bps"], 0.0)
            self.assertGreater(db_row["gamma_alpha_vs_hold_bps"], 800.0)
            self.assertEqual(db_row["verdict"], "INSUFFICIENT_SAMPLES")


if __name__ == "__main__":
    unittest.main()
