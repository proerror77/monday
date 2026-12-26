"""Unit tests for NBA Long-Gamma volatility harvesting replay & score-margin strangle pricing."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.long_gamma_study import (
    EmpiricalMarginModel,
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
    phase: str = "in_play_dead_ball_intermission",
    bb: float = 0.49,
    ba: float = 0.51,
    bid_sz: float = 100.0,
    ask_sz: float = 100.0,
    bid_sz_lvl2: float = 200.0,
    acquisition_error: str | None = None,
) -> dict:
    games = []
    if acquisition_error is None:
        bids = [{"price": bb, "size_shares": bid_sz}]
        if bid_sz_lvl2 > 0:
            bids.append({"price": round(bb - 0.01, 2), "size_shares": bid_sz_lvl2})
        games.append({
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
                "bids": bids,
                "asks": [{"price": ba, "size_shares": ask_sz}, {"price": round(ba + 0.01, 2), "size_shares": 200.0}],
            },
        })
    body = {
        "schema_version": NBA_L2_TAPE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "date_iso": "2026-12-25",
        "captured_utc_ms": ts,
        "prev_frame_sha256": prev_hash,
        "acquisition_error": acquisition_error,
        "games": games,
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
            main_spread_prob=0.50,
            clip_shares=25.0,
        )
        self.assertTrue(rep["is_long_gamma"])
        self.assertGreater(rep["vega_bps_per_pt_sigma"], 0.0)
        self.assertEqual(rep["maker_strangle_cost"], 0.85)
        self.assertLessEqual(rep["maker_ev_sigma_14p0_bps"], rep["mid_ev_sigma_14p0_bps"])
        self.assertIsNotNone(rep["market_implied_sigma_pts"])
        self.assertTrue(rep["taker_fillable"])
        self.assertFalse(rep["executable"])
        be = solve_breakeven_sigma_pts(0.585, 4.5, 0.86, main_spread_mu=3.5)
        self.assertIsNotNone(be)
        self.assertAlmostEqual(1.0 - analytical_pin_corridor_prob(0.585, 4.5, be, main_spread_mu=3.5), 0.86, places=3)

    def test_strangle_rejects_negative_vega_and_jointly_calibrates_off_50pct_spread(self) -> None:
        # 1. Negative-vega structure: main_spread_abs (25.5) outside pin corridor (4.5) must NOT be tagged Long-Gamma
        neg_vega = evaluate_nba_strangle_from_books(
            event_slug="nba-blowout-2026-12-26",
            underdog_team="Dog",
            favorite_team="Fav",
            underdog_ml_book={"best_bid": 0.045, "best_ask": 0.055, "mid": 0.05, "asks": [(0.055, 100.0)]},
            favorite_ml_mid=0.95,
            spread_line_abs=4.5,
            fav_spread_book={"best_bid": 0.885, "best_ask": 0.895, "mid": 0.89, "asks": [(0.895, 100.0)]},
            main_spread_abs=25.5,
            main_spread_prob=0.50,
            clip_shares=25.0,
        )
        self.assertFalse(neg_vega["is_long_gamma"])
        self.assertLess(neg_vega["vega_bps_per_pt_sigma"], 0.0)
        self.assertIsNone(neg_vega["breakeven_sigma_mid_pts"])
        self.assertEqual(neg_vega["verdict"], "NON_LONG_GAMMA_NEGATIVE_VEGA")

        # 2. Consistent Normal(mu=7.3416, sigma=14.0) quotes with off-50% spread (-11.5 @ 0.383223):
        #    joint calibration must recover mu≈7.3416, sigma=14.0, and ~0bp EV (zero phantom edge).
        fair_rep = evaluate_nba_strangle_from_books(
            event_slug="nba-fair-2026-12-26",
            underdog_team="Dog",
            favorite_team="Fav",
            underdog_ml_book={"best_bid": 0.295, "best_ask": 0.305, "mid": 0.30, "asks": [(0.305, 100.0)]},
            favorite_ml_mid=0.70,
            spread_line_abs=11.5,
            fav_spread_book={"best_bid": 0.378223, "best_ask": 0.388223, "mid": 0.383223, "asks": [(0.388223, 100.0)]},
            main_spread_abs=11.5,
            main_spread_prob=0.383223,
            clip_shares=25.0,
        )
        self.assertAlmostEqual(fair_rep["calibrated_margin_mu_pts"], 7.3416, places=2)
        self.assertAlmostEqual(fair_rep["market_implied_sigma_pts"], 14.0, places=1)
        self.assertAlmostEqual(fair_rep["mid_ev_sigma_14p0_bps"], 0.0, places=0)
        self.assertAlmostEqual(fair_rep["maker_ev_sigma_14p0_bps"], 0.0, places=0)
        self.assertNotIn(fair_rep["verdict"], ("TAKER_LONG_GAMMA_CANDIDATE", "MAKER_LONG_GAMMA_CANDIDATE"))

    def test_l2_long_gamma_bracket_enforces_strict_1c_trade_through_and_harvests_oscillation(self) -> None:
        t0 = 1_798_200_000_000
        # 0s: deadball @ 0.49/0.51 -> posts Maker buy @ 0.49
        # 10s: ask touches 0.49 (NOT 1c trade-through!) -> MUST NOT fill
        # 20s: ask trades through to 0.48 (<= 0.49 - 0.01) with sz=50 >= 25 -> FILLS @ 0.49, TP @ 0.57
        # 30s: bid touches 0.57 (NOT 1c trade-through!) -> MUST NOT harvest TP
        # 40s: bid trades through to 0.58 (>= 0.57 + 0.01) with sz=80 >= 25 -> HARVESTS +800bp @ 0.57!
        # 90s: mean-reverts back down to 0.48/0.50 (hold loses, Long-Gamma bracket wins +800bp!)
        frames = []
        prev = "0" * 64
        seq = [
            (0, "in_play_dead_ball_intermission", 0.49, 0.51, 100.0, 100.0),
            (10_000, "in_play_dead_ball_intermission", 0.48, 0.49, 100.0, 50.0),
            (20_000, "in_play_dead_ball_intermission", 0.47, 0.48, 100.0, 50.0),
            (30_000, "in_play_live_active", 0.57, 0.59, 80.0, 100.0),
            (40_000, "in_play_live_active", 0.58, 0.60, 80.0, 100.0),
            (90_000, "in_play_live_active", 0.48, 0.50, 100.0, 100.0),
        ]
        for dt_ms, ph, bb, ba, bsz, asz in seq:
            f = _mk_nba_frame(t0 + dt_ms, prev, phase=ph, bb=bb, ba=ba, bid_sz=bsz, ask_sz=asz)
            prev = f["frame_sha256"]
            frames.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tape = Path(tmp) / "l2_tape.jsonl"
            tape.write_text("\n".join(json.dumps(r) for r in frames) + "\n", encoding="utf-8")
            rep = replay_l2_tape_long_gamma(tape, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            self.assertEqual(rep["verified_frame_count"], 6)
            self.assertEqual(rep["inplay_games_count"], 1)
            prof = rep["game_volatility_profiles"][0]
            self.assertGreater(prof["path_len_pp"], 15.0)
            self.assertGreaterEqual(prof["swings_8pp"], 2)

            db_row = next(r for r in rep["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(db_row["entries_filled"], 1)
            self.assertEqual(db_row["tp_harvests"], 1)
            self.assertEqual(db_row["mean_pnl_bps_per_fill"], 800.0)
            self.assertEqual(db_row["sample_trades"][0]["hold_secs"], 20.0)
            self.assertLess(db_row["buy_and_hold_control_mean_bps"], 0.0)
            self.assertGreater(db_row["gamma_alpha_vs_hold_bps"], 800.0)
            self.assertEqual(db_row["verdict"], "INSUFFICIENT_SAMPLES")

    def test_l2_replay_cancels_on_fail_closed_and_refuses_illiquid_exit_fabrication(self) -> None:
        t0 = 1_798_200_000_000
        # Scenario A: resting quote posted @ 0.49 -> acquisition_error cancels it -> subsequent 0.47/0.48 MUST NOT fill
        frames_a = []
        prev = "0" * 64
        for f_args in [
            {"ts": t0, "phase": "in_play_dead_ball_intermission", "bb": 0.49, "ba": 0.51},
            {"ts": t0 + 10_000, "acquisition_error": "http_503"},
            {"ts": t0 + 20_000, "phase": "in_play_live_active", "bb": 0.47, "ba": 0.48},
        ]:
            f = _mk_nba_frame(prev_hash=prev, **f_args)
            prev = f["frame_sha256"]
            frames_a.append(f)

        # Scenario B: fills @ 0.49 -> drops to 0.35 with only 1 share bid depth (illiquid) -> MUST NOT synthesize exit
        frames_b = []
        prev = "0" * 64
        for f_args in [
            {"ts": t0, "phase": "in_play_dead_ball_intermission", "bb": 0.49, "ba": 0.51, "bid_sz": 100.0, "ask_sz": 100.0, "bid_sz_lvl2": 200.0},
            {"ts": t0 + 10_000, "phase": "in_play_dead_ball_intermission", "bb": 0.47, "ba": 0.48, "bid_sz": 100.0, "ask_sz": 100.0, "bid_sz_lvl2": 200.0},
            {"ts": t0 + 20_000, "phase": "in_play_live_active", "bb": 0.35, "ba": 0.37, "bid_sz": 1.0, "ask_sz": 100.0, "bid_sz_lvl2": 0.0},
        ]:
            f = _mk_nba_frame(prev_hash=prev, **f_args)
            prev = f["frame_sha256"]
            frames_b.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tape_a = Path(tmp) / "tape_a.jsonl"
            tape_a.write_text("\n".join(json.dumps(r) for r in frames_a) + "\n", encoding="utf-8")
            rep_a = replay_l2_tape_long_gamma(tape_a, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            row_a = next(r for r in rep_a["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(row_a["quotes_canceled_fail_closed"], 1)
            self.assertEqual(row_a["entries_filled"], 0)

            tape_b = Path(tmp) / "tape_b.jsonl"
            tape_b.write_text("\n".join(json.dumps(r) for r in frames_b) + "\n", encoding="utf-8")
            rep_b = replay_l2_tape_long_gamma(tape_b, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            row_b = next(r for r in rep_b["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(row_b["entries_filled"], 1)
            self.assertEqual(row_b["sl_exits"], 0)
            self.assertGreaterEqual(row_b["illiquid_sl_blocks"], 1)
            self.assertEqual(row_b["unclosed_illiquid_positions"], 1)
            self.assertIsNone(row_b["mean_pnl_bps_per_fill"])
            self.assertIsNone(row_b["buy_and_hold_control_mean_bps"])
            self.assertEqual(row_b["verdict"], "UNEVALUABLE_ILLIQUID_EXIT")

    def test_l2_replay_triggers_stop_loss_on_gap_down_fill_frame_and_blocks_promotion_without_control(self) -> None:
        t0 = 1_798_200_000_000
        # 1. Gap-down fill frame (0.49/0.51 -> 0.20/0.21 -> 0.58/0.60) MUST trigger stop-loss immediately,
        #    never claiming a +800bp TP harvest on the rebound.
        frames_gap = []
        prev = "0" * 64
        for dt_ms, ph, bb, ba in [
            (0, "in_play_dead_ball_intermission", 0.49, 0.51),
            (10_000, "in_play_live_active", 0.20, 0.21),
            (20_000, "in_play_live_active", 0.58, 0.60),
        ]:
            f = _mk_nba_frame(t0 + dt_ms, prev, phase=ph, bb=bb, ba=ba, bid_sz=100.0, ask_sz=100.0)
            prev = f["frame_sha256"]
            frames_gap.append(f)

        # 2. 15 games with +800bp TP harvest but illiquid terminal bid (1 share) MUST NOT promote to candidate
        frames_ctrl = []
        prev = "0" * 64
        for g_idx in range(15):
            base = t0 + g_idx * 100_000
            slug = f"nba-g{g_idx:02d}-opp-2026-12-25"
            for dt_ms, ph, bb, ba, bsz, bsz2 in [
                (0, "in_play_dead_ball_intermission", 0.49, 0.51, 100.0, 200.0),
                (10_000, "in_play_dead_ball_intermission", 0.47, 0.48, 100.0, 200.0),
                (20_000, "in_play_live_active", 0.58, 0.60, 100.0, 200.0),
                (30_000, "in_play_live_active", 0.45, 0.47, 1.0, 0.0),
            ]:
                body = {
                    "schema_version": NBA_L2_TAPE_SCHEMA,
                    "execution_mode": EXECUTION_MODE,
                    "date_iso": "2026-12-25",
                    "captured_utc_ms": base + dt_ms,
                    "prev_frame_sha256": prev,
                    "acquisition_error": None,
                    "games": [{
                        "poly_slug": slug,
                        "away_team": "SAS",
                        "home_team": "NYK",
                        "phase": ph,
                        "away_l2": {
                            "best_bid": bb,
                            "best_ask": ba,
                            "mid_price": round(0.5 * (bb + ba), 4),
                            "spread_bps": round((ba - bb) * 10_000.0, 2),
                            "crossed": False,
                            "bids": [{"price": bb, "size_shares": bsz}] + ([{"price": round(bb - 0.01, 2), "size_shares": bsz2}] if bsz2 > 0 else []),
                            "asks": [{"price": ba, "size_shares": 100.0}],
                        },
                    }],
                }
                f = {**body, "frame_sha256": sha256_jcs_value(body)}
                prev = f["frame_sha256"]
                frames_ctrl.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tape_gap = Path(tmp) / "gap.jsonl"
            tape_gap.write_text("\n".join(json.dumps(r) for r in frames_gap) + "\n", encoding="utf-8")
            rep_gap = replay_l2_tape_long_gamma(tape_gap, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            row_gap = next(r for r in rep_gap["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(row_gap["entries_filled"], 1)
            self.assertEqual(row_gap["sl_exits"], 1)
            self.assertEqual(row_gap["tp_harvests"], 0)
            self.assertLess(row_gap["mean_pnl_bps_per_fill"], -2000.0)

            tape_ctrl = Path(tmp) / "ctrl.jsonl"
            tape_ctrl.write_text("\n".join(json.dumps(r) for r in frames_ctrl) + "\n", encoding="utf-8")
            rep_ctrl = replay_l2_tape_long_gamma(tape_ctrl, clip_shares=25.0, tp_grid_bps=(800,), sl_grid_bps=(1200,))
            row_ctrl = next(r for r in rep_ctrl["bracket_grid"] if r["entry_mode"] == "deadball_at_bid")
            self.assertEqual(row_ctrl["entries_filled"], 15)
            self.assertEqual(row_ctrl["tp_harvests"], 15)
            self.assertEqual(row_ctrl["mean_pnl_bps_per_fill"], 800.0)
            self.assertEqual(row_ctrl["illiquid_hold_baselines"], 15)
            self.assertIsNone(row_ctrl["buy_and_hold_control_mean_bps"])
            self.assertEqual(row_ctrl["verdict"], "UNEVALUABLE_CONTROL_BASELINE")

    def test_empirical_margin_model_conditions_on_ou_and_decomposes_vegas_ml_vs_vol(self) -> None:
        # Build synthetic 100-game empirical dataset:
        # - low_ou + heavy_9plus has tight residuals (sigma ~ 6 pts -> high pin probability)
        # - mid_5_8p5 + high_ou has wide residuals (sigma ~ 20 pts -> low pin probability)
        games = []
        for i in range(50):
            r = -10.0 + (20.0 * i / 49.0)  # tight [-10, +10]
            games.append({"closing_spread_abs": 10.5, "closing_ou": 212.0, "residual": r})
        for i in range(50):
            r = -35.0 + (70.0 * i / 49.0)  # wide [-35, +35]
            games.append({"closing_spread_abs": 5.5, "closing_ou": 236.0, "residual": r})
        model = EmpiricalMarginModel(games, min_cell_n=40)

        # Heavy slow-pace game: empirical pin probability is high -> rejects Gaussian-looking edge
        slow_rep = evaluate_nba_strangle_from_books(
            event_slug="nba-slow-2026-12-26",
            underdog_team="Dog",
            favorite_team="Fav",
            underdog_ml_book={"best_bid": 0.24, "best_ask": 0.25, "mid": 0.245, "asks": [(0.25, 100.0)]},
            favorite_ml_mid=0.755,
            spread_line_abs=11.5,
            fav_spread_book={"best_bid": 0.44, "best_ask": 0.46, "mid": 0.45, "asks": [(0.46, 100.0)]},
            main_spread_abs=10.5,
            main_spread_prob=0.50,
            empirical_model=model,
            closing_ou=212.0,
            clip_shares=25.0,
        )
        self.assertEqual(slow_rep["empirical_calibration"]["bucket_label"], "heavy_9plus__low_ou")
        self.assertLess(slow_rep["empirical_mid_ev_bps"], 0.0)
        self.assertEqual(slow_rep["verdict"], "NO_TRADE_EFFICIENT_PIN")

        # Mid-spread fast-pace game with Vegas ML dislocation: decomposes ML edge + pure empirical vol edge
        fast_rep = evaluate_nba_strangle_from_books(
            event_slug="nba-fast-2026-12-26",
            underdog_team="Wizards",
            favorite_team="Blazers",
            underdog_ml_book={"best_bid": 0.32, "best_ask": 0.33, "mid": 0.325, "asks": [(0.33, 100.0)]},
            favorite_ml_mid=0.675,
            spread_line_abs=7.5,
            fav_spread_book={"best_bid": 0.42, "best_ask": 0.44, "mid": 0.43, "asks": [(0.44, 100.0)]},
            main_spread_abs=5.5,
            main_spread_prob=0.505,
            empirical_model=model,
            closing_ou=236.0,
            vegas_fav_ml_prob=0.6641,
            clip_shares=25.0,
        )
        self.assertEqual(fast_rep["empirical_calibration"]["bucket_label"], "mid_5_8p5__high_ou")
        self.assertAlmostEqual(fast_rep["vegas_ml_dislocation_bps"], 109.0, places=0)
        self.assertIsNotNone(fast_rep["pure_empirical_vol_edge_bps"])
        self.assertGreater(fast_rep["empirical_mid_ev_bps"], 100.0)
        self.assertIn(fast_rep["verdict"], ("EMPIRICAL_TAKER_LONG_GAMMA_CANDIDATE", "EMPIRICAL_MAKER_LONG_GAMMA_CANDIDATE"))

        # Skewed empirical negative-vega pool (900x -2 and 100x +18, mu=10, K=7.5): MUST NOT promote as Long-Gamma
        skewed_games = [{"closing_spread_abs": 10.0, "closing_ou": 225.0, "residual": -2.0}] * 900 + [
            {"closing_spread_abs": 10.0, "closing_ou": 225.0, "residual": 18.0}
        ] * 100
        skewed_model = EmpiricalMarginModel(skewed_games, min_cell_n=100)
        skewed_rep = evaluate_nba_strangle_from_books(
            event_slug="nba-skewed-2026-12-26",
            underdog_team="Dog",
            favorite_team="Fav",
            underdog_ml_book={"best_bid": 0.23, "best_ask": 0.24, "mid": 0.235, "asks": [(0.24, 100.0)]},
            favorite_ml_mid=0.765,
            spread_line_abs=7.5,
            fav_spread_book={"best_bid": 0.36, "best_ask": 0.37, "mid": 0.365, "asks": [(0.37, 100.0)]},
            main_spread_abs=10.0,
            main_spread_prob=0.50,
            empirical_model=skewed_model,
            closing_ou=225.0,
            clip_shares=25.0,
        )
        self.assertFalse(skewed_rep["empirical_calibration"]["empirical_is_long_gamma"])
        self.assertFalse(skewed_rep["is_long_gamma"])
        self.assertEqual(skewed_rep["verdict"], "NON_LONG_GAMMA_NEGATIVE_VEGA")


if __name__ == "__main__":
    unittest.main()
