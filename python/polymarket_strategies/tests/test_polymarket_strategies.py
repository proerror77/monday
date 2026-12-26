"""Unit tests for Route 1 (Crypto Vol Surface vs Deribit) and Route 3 (Shock-Gated 0-Fee MM)."""

from __future__ import annotations

import datetime
import json
import math
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.long_gamma_study import NBA_L2_TAPE_SCHEMA
from python.nba_backtest.spec import EXECUTION_MODE, sha256_jcs_value
from python.polymarket_strategies.crypto_vol_surface import (
    _extract_verified_binance_klines_range,
    _extract_verified_window_range,
    _walk_l2_for_shares,
    bgk_one_touch_prob,
    breeden_litzenberger_digital_prob,
    detect_cross_event_parity_violations,
    evaluate_crypto_leg_against_deribit,
    invert_digital_iv,
    invert_one_touch_iv,
    parse_deribit_chain,
    run_crypto_vol_surface_daemon,
    verify_crypto_vol_tape,
)
from python.polymarket_strategies.shock_gated_mm import (
    replay_combinatorial_tape_mm,
    replay_nba_tape_mm,
)


def _norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def _bs_call(spot: float, strike: float, t: float, sigma: float) -> float:
    srt = sigma * math.sqrt(t)
    d1 = (math.log(spot / strike) + 0.5 * sigma * sigma * t) / srt
    d2 = d1 - srt
    return spot * _norm_cdf(d1) - strike * _norm_cdf(d2)


def _build_synthetic_deribit_chain(
    *,
    spot: float = 50_000.0,
    now_utc: datetime.datetime | None = None,
    skew_per_1k: float = 0.015,
) -> dict:
    now = now_utc or datetime.datetime(2026, 12, 26, 10, 0, tzinfo=datetime.timezone.utc)
    summaries = []
    for exp_code, exp_dt, base_iv in [
        ("27DEC26", datetime.datetime(2026, 12, 27, 8, 0, tzinfo=datetime.timezone.utc), 0.45),
        ("28DEC26", datetime.datetime(2026, 12, 28, 8, 0, tzinfo=datetime.timezone.utc), 0.50),
    ]:
        t = (exp_dt - now).total_seconds() / (365.0 * 86400.0)
        for strike in range(44_000, 56_500, 500):
            # Realistic negative skew (higher IV on downside puts) + wing smile
            dist_k = (strike - spot) / 1000.0
            iv = max(0.20, base_iv - skew_per_1k * dist_k + 0.004 * dist_k * dist_k)
            c_usd = _bs_call(spot, strike, t, iv)
            summaries.append({
                "instrument_name": f"BTC-{exp_code}-{strike}-C",
                "mark_iv": iv * 100.0,
                "mark_price": c_usd / spot,
                "underlying_price": spot,
            })
            if strike < spot:
                summaries.append({
                    "instrument_name": f"BTC-{exp_code}-{strike}-P",
                    "mark_iv": iv * 100.0,
                    "mark_price": max(0.0, (c_usd - spot + strike) / spot),
                    "underlying_price": spot,
                })
    return parse_deribit_chain(spot_usd=spot, summaries=summaries, now_utc=now)


def _mk_nba_frame(
    ts: int,
    prev_hash: str,
    *,
    phase: str = "in_play_dead_ball_intermission",
    bb: float = 0.49,
    ba: float = 0.51,
    bid_sz: float = 100.0,
    ask_sz: float = 100.0,
    acquisition_error: str | None = None,
) -> dict:
    games = []
    if acquisition_error is None:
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
                "bids": [{"price": bb, "size_shares": bid_sz}, {"price": round(bb - 0.01, 2), "size_shares": 200.0}],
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


class CryptoVolSurfaceTests(unittest.TestCase):
    def test_breeden_litzenberger_incorporates_skew_and_bgk_reduces_touch_prob(self) -> None:
        chain = _build_synthetic_deribit_chain(spot=50_000.0, skew_per_1k=0.015)
        t_31h = 31.0 / (365.0 * 24.0)
        p_48k = breeden_litzenberger_digital_prob(chain, strike=48_000.0, t_years=t_31h)
        p_50k = breeden_litzenberger_digital_prob(chain, strike=50_000.0, t_years=t_31h)
        p_52k = breeden_litzenberger_digital_prob(chain, strike=52_000.0, t_years=t_31h)
        self.assertIsNotNone(p_48k)
        self.assertIsNotNone(p_50k)
        self.assertIsNotNone(p_52k)
        self.assertGreater(p_48k, p_50k)
        self.assertGreater(p_50k, p_52k)

        # BGK discrete monitoring strictly reduces one-touch hit prob relative to continuous (dt=0)
        p_cont = bgk_one_touch_prob(spot=50_000.0, barrier=54_000.0, t_years=t_31h, sigma=0.55, monitoring_dt_years=0.0)
        p_1m = bgk_one_touch_prob(spot=50_000.0, barrier=54_000.0, t_years=t_31h, sigma=0.55)
        self.assertLess(p_1m, p_cont)
        self.assertGreater(p_1m, 0.0)

        # Smooth local derivative across strike grid: no jump between 49999.99 / 50000 / 50000.01
        p_lo = breeden_litzenberger_digital_prob(chain, strike=49_999.99, t_years=t_31h)
        p_mid = breeden_litzenberger_digital_prob(chain, strike=50_000.00, t_years=t_31h)
        p_hi = breeden_litzenberger_digital_prob(chain, strike=50_000.01, t_years=t_31h)
        self.assertIsNotNone(p_lo)
        self.assertIsNotNone(p_mid)
        self.assertIsNotNone(p_hi)
        self.assertLess(abs(p_lo - p_mid), 0.001)
        self.assertLess(abs(p_mid - p_hi), 0.001)

        # Fail-closed candle coverage validator: partial/gapped windows MUST return None
        t_start = 1_798_000_000_000
        t_end = t_start + 5 * 3_600_000
        # Only trailing candle returned -> incomplete coverage -> None
        self.assertIsNone(
            _extract_verified_window_range(
                {"status": "ok", "ticks": [t_end], "high": [51000.0], "low": [49000.0]},
                start_ms=t_start,
                end_ms=t_end,
            )
        )
        # Missing middle candle (2h gap) -> None
        self.assertIsNone(
            _extract_verified_window_range(
                {
                    "status": "ok",
                    "ticks": [t_start, t_start + 3_600_000, t_start + 3 * 3_600_000, t_start + 4 * 3_600_000, t_end],
                    "high": [50100.0] * 5,
                    "low": [49900.0] * 5,
                },
                start_ms=t_start,
                end_ms=t_end,
            )
        )
        # Complete contiguous hourly coverage -> returns exact (min_low, max_high)
        full_ticks = [t_start + i * 3_600_000 for i in range(6)]
        self.assertEqual(
            _extract_verified_window_range(
                {"status": "ok", "ticks": full_ticks, "high": [50100, 50500, 50200, 50300, 50400, 50000], "low": [49800, 49500, 49900, 49700, 49600, 49900]},
                start_ms=t_start,
                end_ms=t_end,
            ),
            (49500.0, 50500.0),
        )

        # Unreachable One-Touch IV (spot=50k, barrier=60k, 2h, p=0.5) MUST return None instead of 300.0
        self.assertIsNone(
            invert_one_touch_iv(spot=50_000.0, barrier=60_000.0, t_years=2.0 / (365.0 * 24.0), target_prob=0.5)
        )

        # Binance klines coverage validator: reject gaps / partial windows, accept full contiguous 1h coverage
        b_full = [[t_start + i * 3_600_000, "50000", "50500", "49500", "50000"] for i in range(6)]
        self.assertEqual(
            _extract_verified_binance_klines_range(b_full, start_ms=t_start, end_ms=t_end),
            (49500.0, 50500.0),
        )
        self.assertIsNone(
            _extract_verified_binance_klines_range([b_full[-1]], start_ms=t_start, end_ms=t_end)
        )

        # Per-level nonlinear V2 taker fee accumulation must strictly differ from VWAP fee on split fills
        w_split = _walk_l2_for_shares([(0.21, 12.5), (0.80, 12.5)], 25.0, fee_rate=0.072)
        expected_avg_fee = 0.5 * (0.21 * 0.79 * 0.072 + 0.80 * 0.20 * 0.072)
        self.assertTrue(w_split["fillable"])
        self.assertAlmostEqual(w_split["avg_fee_per_share"], expected_avg_fee, places=6)

        # Fail-closed when target maturity is wildly beyond Deribit coverage
        self.assertIsNone(breeden_litzenberger_digital_prob(chain, strike=50_000.0, t_years=1.0))

    def test_detects_overpriced_one_touch_lottery_wing_and_cross_event_parity(self) -> None:
        chain = _build_synthetic_deribit_chain(spot=50_000.0)
        t_40h = 40.0 / (365.0 * 24.0)
        # Retail bids up Touch $55,000 to 0.085/0.095 when Deribit fair is ~0.03 -> SELL LOTTERY WING (BUY_NO)
        res = evaluate_crypto_leg_against_deribit(
            asset="BTC",
            event_slug="what-price-will-bitcoin-hit",
            question="Will Bitcoin reach $55,000?",
            payoff_type="one_touch_up",
            strike=55_000.0,
            t_years=t_40h,
            chain=chain,
            yes_book={
                "best_bid": 0.085,
                "best_ask": 0.095,
                "mid": 0.090,
                "bids": [(0.085, 200.0)],
                "asks": [(0.095, 200.0)],
            },
            prior_touch_verified_untouched=True,
            clip_shares=25.0,
        )
        self.assertIsNotNone(res)
        self.assertEqual(res["recommended_side"], "BUY_NO")
        self.assertGreater(res["vol_spread_pts"], 5.0)
        self.assertLessEqual(res["maker_edge_bps"], res["mid_edge_bps"])
        self.assertIn(res["verdict"], ("TAKER_BUY_NO_CANDIDATE", "MAKER_SELL_LOTTERY_WING_CANDIDATE"))
        self.assertFalse(res["executable"])

        # Already-crossed or unverified One-Touch barrier MUST fail-closed (return None)
        self.assertIsNone(
            evaluate_crypto_leg_against_deribit(
                asset="BTC",
                event_slug="already-hit",
                question="Will Bitcoin reach $44,000?",
                payoff_type="one_touch_up",
                strike=44_000.0,
                t_years=t_40h,
                chain=chain,
                yes_book={"best_bid": 0.97, "best_ask": 0.98, "mid": 0.975, "bids": [(0.97, 200.0)], "asks": [(0.98, 200.0)]},
                prior_touch_verified_untouched=True,
            )
        )
        self.assertIsNone(
            evaluate_crypto_leg_against_deribit(
                asset="BTC",
                event_slug="unverified-window",
                question="Will Bitcoin reach $55,000?",
                payoff_type="one_touch_up",
                strike=55_000.0,
                t_years=t_40h,
                chain=chain,
                yes_book={"best_bid": 0.085, "best_ask": 0.095, "mid": 0.090, "bids": [(0.085, 200.0)], "asks": [(0.095, 200.0)]},
                prior_touch_verified_untouched=None,
            )
        )

        # Non-monotonic OTM digital IV inversion (K > S, T=0.25, sigma=0.50 -> p≈0.3890167) must recover 50.0%
        iv_otm = invert_digital_iv(spot=50_000.0, strike=52_000.0, t_years=0.25, target_prob=0.3890167)
        self.assertIsNotNone(iv_otm)
        self.assertAlmostEqual(iv_otm, 50.0, places=1)

        # Cross-event parity matches exact end_ts (same day but different end_ts MUST NOT match)
        viols_diff_ts = detect_cross_event_parity_violations(
            above_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike": 50000.0, "yes_book": {"best_bid": 0.49, "best_ask": 0.51, "mid": 0.50}},
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike": 52000.0, "yes_book": {"best_bid": 0.19, "best_ask": 0.21, "mid": 0.20}},
            ],
            bracket_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 5000.0, "strike_lo": 50000.0, "strike_hi": 52000.0, "yes_book": {"best_bid": 0.35, "best_ask": 0.37, "mid": 0.36}},
            ],
            touch_legs=[],
        )
        self.assertEqual(viols_diff_ts, [])

        # Disjoint One-Touch window (starts AFTER Above expiry) MUST NOT report monotonicity violation
        viols_disjoint = detect_cross_event_parity_violations(
            above_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike": 52000.0, "yes_book": {"best_bid": 0.55, "best_ask": 0.57, "mid": 0.56}},
            ],
            bracket_legs=[],
            touch_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-28", "start_ts": 2000.0, "end_ts": 3000.0, "strike": 52000.0, "payoff_type": "one_touch_up", "yes_book": {"best_bid": 0.15, "best_ask": 0.17, "mid": 0.16}},
            ],
        )
        self.assertEqual(viols_disjoint, [])

        # Exact end_ts parity & overlapping One-Touch window violation IS detected
        viols = detect_cross_event_parity_violations(
            above_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike": 50000.0, "yes_book": {"best_bid": 0.49, "best_ask": 0.51, "mid": 0.50}},
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike": 52000.0, "yes_book": {"best_bid": 0.19, "best_ask": 0.21, "mid": 0.20}},
            ],
            bracket_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-27", "end_ts": 1000.0, "strike_lo": 50000.0, "strike_hi": 52000.0, "yes_book": {"best_bid": 0.35, "best_ask": 0.37, "mid": 0.36}},
            ],
            touch_legs=[
                {"asset": "BTC", "end_date_day": "2026-12-28", "start_ts": 500.0, "end_ts": 2000.0, "strike": 52000.0, "payoff_type": "one_touch_up", "yes_book": {"best_bid": 0.15, "best_ask": 0.17, "mid": 0.16}},
            ],
        )
        types = {v["parity_type"] for v in viols}
        self.assertIn("bracket_vs_digital_call_spread", types)
        self.assertIn("one_touch_below_european_digital", types)

    def test_daemon_refuses_to_append_to_truncated_or_corrupted_tape(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sdir = Path(tmp)
            tape = sdir / "surface_tape.jsonl"
            tape.write_text('{"schema_version":', encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_crypto_vol_tape(tape)
            with self.assertRaises(ValueError):
                run_crypto_vol_surface_daemon(state_dir=sdir, max_cycles=1)
            # File must remain untouched (not concatenated with a new JSON object)
            self.assertEqual(tape.read_text(encoding="utf-8"), '{"schema_version":')
            st = json.loads((sdir / "status.json").read_text(encoding="utf-8"))
            self.assertFalse(st["ok"])
            self.assertIn("tape_integrity_failed", st["last_error"])

            # Non-monotonic scan timestamp MUST be rejected without corrupting existing valid tape
            sdir2 = Path(tmp) / "mono"
            sdir2.mkdir()
            tape2 = sdir2 / "surface_tape.jsonl"
            body1 = {
                "schema_version": "monday.polymarket_crypto_vol_surface.v1",
                "execution_mode": EXECUTION_MODE,
                "executable": False,
                "captured_utc_ms": 2000,
                "prev_frame_sha256": "0" * 64,
                "cadence_regime": "calm",
                "max_spot_move_bps": 0.0,
                "top_maker_edge_bps": 0.0,
                "summary": {"assets": {}},
                "parity_violations": [],
                "top_opportunities": [],
            }
            frame1 = {**body1, "frame_sha256": sha256_jcs_value(body1)}
            tape2.write_text(json.dumps(frame1, separators=(",", ":"), sort_keys=True) + "\n", encoding="utf-8")
            from unittest.mock import patch
            with patch(
                "python.polymarket_strategies.crypto_vol_surface.scan_live_crypto_vol_surface",
                return_value={
                    "captured_utc_ms": 1000,
                    "captured_iso": "2026-12-26T00:00:01+00:00",
                    "summary": {"assets": {}},
                    "parity_violations": [],
                    "top_opportunities": [],
                },
            ):
                st2 = run_crypto_vol_surface_daemon(state_dir=sdir2, max_cycles=1)
            self.assertFalse(st2["ok"])
            self.assertIn("non_monotonic_timestamp", st2["last_error"])
            cnt, _, last_ts = verify_crypto_vol_tape(tape2)
            self.assertEqual(cnt, 1)
            self.assertEqual(last_ts, 2000)


class ShockGatedMarketMakingTests(unittest.TestCase):
    def test_shock_gated_mm_captures_round_trip_spread_and_saves_adverse_selection(self) -> None:
        t0 = 1_798_200_000_000
        # Phase 1: calm dead-ball oscillation -> both bid @ 0.49 and ask @ 0.51 get strict 1c trade-through round-trip!
        # Phase 2: violent 10pp informed jump down -> shock shield triggers cooldown and stops ungated MM from bleeding further
        # Phase 1: calm dead-ball mean-reverting oscillation (with 100bp extra cushion)
        #   t=0:   0.48/0.52 -> posts bid @ 0.47, ask @ 0.53
        #   t=10s: 0.45/0.46 -> 1c thru bid @ 0.47 -> fills BUY @ 0.47; posts skewed ask @ 0.47
        #   t=15s: 0.47/0.49 -> bid=0.47 does NOT 1c-thru ask @ 0.47; refreshes ask @ 0.50
        #   t=20s: 0.51/0.53 -> 1c thru ask @ 0.50 -> fills SELL @ 0.50 (+$0.75 round-trip profit!)
        # Phase 2: violent 10pp informed crash -> shock shield triggers cooldown and beats ungated naive MM
        seq = [
            (0, "in_play_dead_ball_intermission", 0.48, 0.52),
            (10_000, "in_play_dead_ball_intermission", 0.45, 0.46),
            (15_000, "in_play_dead_ball_intermission", 0.47, 0.49),
            (20_000, "in_play_dead_ball_intermission", 0.51, 0.53),
            (30_000, "in_play_live_active", 0.49, 0.51),
            (40_000, "in_play_live_active", 0.39, 0.41),
            (50_000, "in_play_live_active", 0.25, 0.27),
            (60_000, "in_play_live_active", 0.25, 0.27),
        ]
        frames = []
        prev = "0" * 64
        for dt_ms, ph, bb, ba in seq:
            f = _mk_nba_frame(t0 + dt_ms, prev, phase=ph, bb=bb, ba=ba)
            prev = f["frame_sha256"]
            frames.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tape = Path(tmp) / "nba_mm.jsonl"
            tape.write_text("\n".join(json.dumps(r) for r in frames) + "\n", encoding="utf-8")
            rep = replay_nba_tape_mm(tape, clip_shares=25.0, jump_cancel_bps=500.0)
            db_arm = rep["arms"]["deadball_only_as_mm"]
            shield_arm = rep["arms"]["inplay_shock_shield_as_mm"]
            naive_arm = rep["arms"]["ungated_naive_mm_control"]

            self.assertGreaterEqual(db_arm["round_trips_completed"], 1)
            self.assertGreater(db_arm["net_pnl_usd"], 0.0)
            self.assertGreaterEqual(shield_arm["shock_triggers"], 1)
            # Shock shield + AS skew strictly outperforms ungated naive MM and skew-only control during crash
            self.assertGreater(shield_arm["net_pnl_usd"], naive_arm["net_pnl_usd"])
            self.assertGreater(rep["shock_shield_net_pnl_delta_usd"], 0.0)
            self.assertGreater(rep["combined_vs_naive_net_pnl_delta_usd"], 0.0)

            # With jump_cancel_bps=10000 (0 shock triggers), pure shock_shield delta MUST be exact 0.0
            rep_no_trig = replay_nba_tape_mm(tape, clip_shares=25.0, jump_cancel_bps=10_000.0)
            self.assertEqual(rep_no_trig["arms"]["inplay_shock_shield_as_mm"]["shock_triggers"], 0)
            self.assertEqual(rep_no_trig["shock_shield_net_pnl_delta_usd"], 0.0)

    def test_combinatorial_mm_replay_handles_fail_closed_cancels_and_terminal_fail_closed(self) -> None:
        t0 = 1_798_200_000_000
        snaps = [
            {"captured_utc_ms": t0, "l2_books": {"tok1": {"bids": [[0.49, 100.0]], "asks": [[0.51, 100.0]]}}},
            {"captured_utc_ms": t0 + 10_000, "l2_books": {}},  # empty books -> fail-closed cancel!
            {"captured_utc_ms": t0 + 20_000, "l2_books": {"tok1": {"bids": [[0.47, 100.0]], "asks": [[0.48, 100.0]]}}},
        ]
        # Open inventory ending on a fail-closed terminal frame MUST NOT liquidate at stale historical book
        snaps_stale_term = [
            {"captured_utc_ms": t0, "l2_books": {"tok1": {"bids": [[0.48, 100.0]], "asks": [[0.52, 100.0]]}}},
            {"captured_utc_ms": t0 + 10_000, "l2_books": {"tok1": {"bids": [[0.45, 100.0]], "asks": [[0.46, 100.0]]}}},
            {"captured_utc_ms": t0 + 20_000, "l2_books": {}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            sp = Path(tmp) / "snaps.jsonl"
            sp.write_text("\n".join(json.dumps(r) for r in snaps) + "\n", encoding="utf-8")
            rep = replay_combinatorial_tape_mm(sp, clip_shares=25.0)
            self.assertEqual(rep["arms"]["shock_shield_as_mm"]["total_fills"], 0)
            self.assertGreaterEqual(rep["arms"]["shock_shield_as_mm"]["cancels_fail_closed"], 2)

            sp2 = Path(tmp) / "snaps_stale.jsonl"
            sp2.write_text("\n".join(json.dumps(r) for r in snaps_stale_term) + "\n", encoding="utf-8")
            rep2 = replay_combinatorial_tape_mm(sp2, clip_shares=25.0)
            arm2 = rep2["arms"]["shock_shield_as_mm"]
            self.assertEqual(arm2["bid_fills"], 1)
            self.assertEqual(arm2["unclosed_illiquid_markets"], 1)
            self.assertIsNone(arm2["net_pnl_usd"])
            self.assertEqual(arm2["verdict"], "UNEVALUABLE_ILLIQUID_TERMINAL")

            # Out-of-order timestamps (1000 -> 3000 -> 2000) MUST fail-closed with ValueError
            sp3 = Path(tmp) / "snaps_ooo.jsonl"
            sp3.write_text(
                "\n".join(json.dumps(r) for r in [
                    {"captured_utc_ms": 1000, "l2_books": {"tok1": {"bids": [[0.48, 100.0]], "asks": [[0.52, 100.0]]}}},
                    {"captured_utc_ms": 3000, "l2_books": {"tok1": {"bids": [[0.45, 100.0]], "asks": [[0.46, 100.0]]}}},
                    {"captured_utc_ms": 2000, "l2_books": {"tok1": {"bids": [[0.50, 100.0]], "asks": [[0.52, 100.0]]}}},
                ]) + "\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                replay_combinatorial_tape_mm(sp3, clip_shares=25.0)


if __name__ == "__main__":
    unittest.main()
