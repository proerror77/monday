"""Unit tests for strict-PIT Route 1 Crypto Vol Surface 0-Fee Maker Replay Engine."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.spec import EXECUTION_MODE, sha256_jcs_value
from python.polymarket_strategies.crypto_vol_replay import replay_crypto_vol_tape
from python.polymarket_strategies.crypto_vol_surface import CRYPTO_VOL_SURFACE_SCHEMA


def _mk_vol_frame(ts: int, prev_hash: str, legs_l2: list[dict]) -> dict:
    body = {
        "schema_version": CRYPTO_VOL_SURFACE_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "executable": False,
        "captured_utc_ms": ts,
        "prev_frame_sha256": prev_hash,
        "cadence_regime": "shock_fast",
        "max_spot_move_bps": 40.0,
        "top_maker_edge_bps": 400.0,
        "summary": {"assets": {"BTC": {"spot_usd": 49000.0, "deribit_expiries": 13}}},
        "parity_violations": [],
        "top_opportunities": [],
        "legs_l2": legs_l2,
    }
    return {**body, "frame_sha256": sha256_jcs_value(body)}


def _leg(
    tid: str,
    *,
    payoff_type: str = "one_touch_up",
    bb: float = 0.52,
    ba: float = 0.54,
    bid_sz: float = 100.0,
    ask_sz: float = 100.0,
    deribit_fair: float = 0.45,
    side: str = "BUY_NO",
    maker_edge_bps: float = 800.0,
) -> dict:
    return {
        "token_id": tid,
        "asset": "BTC",
        "event_slug": "what-price-will-bitcoin-hit",
        "payoff_type": payoff_type,
        "strike_usd": 50000.0,
        "end_ts": 1_798_500_000,
        "deribit_fair_yes": deribit_fair,
        "recommended_side": side,
        "mid_edge_bps": maker_edge_bps,
        "maker_edge_bps": maker_edge_bps,
        "spread_bps": round((ba - bb) * 10_000.0, 1),
        "verdict": "MAKER_SELL_LOTTERY_WING_CANDIDATE",
        "bids": [[bb, bid_sz], [round(bb - 0.01, 2), 200.0]],
        "asks": [[ba, ask_sz], [round(ba + 0.01, 2), 200.0]],
    }


class CryptoVolReplayTests(unittest.TestCase):
    def test_strict_1c_trade_through_buy_no_reversion_and_cancel_on_vanish(self) -> None:
        t0 = 1_798_280_000_000
        prev = "0" * 64
        frames = []
        # Leg A (tokA): upside one-touch overpriced at 0.52/0.54 vs Deribit 0.45 -> posts BUY_NO @ 0.46 (YES ask 0.54)
        #   t+10s: YES bid touches 0.54 (NOT 1c trade-through!) -> MUST NOT fill
        #   t+20s: YES bid trades through to 0.55 (>= 0.54 + 0.01, sz=80>=25) -> FILLS BUY_NO @ 0.46!
        #   t+320s (300s markout): Polymarket mean-reverts down to 0.43/0.45 -> NO exit bid = 0.55 -> positive net liq markout!
        # Leg B (tokB): posts BUY_NO at t0 -> vanishes at t+10s -> canceled fail-closed -> reappears at t+20s MUST NOT fill
        seq = [
            (0, [_leg("tokA", bb=0.52, ba=0.54), _leg("tokB", bb=0.52, ba=0.54)]),
            (10_000, [_leg("tokA", bb=0.54, ba=0.56)]),  # tokB vanished -> canceled!
            (20_000, [_leg("tokA", bb=0.55, ba=0.57, bid_sz=80.0), _leg("tokB", bb=0.55, ba=0.57, bid_sz=80.0)]),
            (80_000, [_leg("tokA", bb=0.46, ba=0.48, ask_sz=100.0)]),
            (320_000, [_leg("tokA", bb=0.43, ba=0.45, ask_sz=100.0)]),
        ]
        for dt_ms, legs in seq:
            f = _mk_vol_frame(t0 + dt_ms, prev, legs)
            prev = f["frame_sha256"]
            frames.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tp = Path(tmp) / "surface_tape.jsonl"
            tp.write_text("\n".join(json.dumps(r) for r in frames) + "\n", encoding="utf-8")
            rep = replay_crypto_vol_tape(tp, min_edge_bps=150.0, clip_shares=25.0, min_samples=1)
            arm = rep["arms"]["upside_lottery_buy_no"]
            self.assertEqual(arm["fills_count"], 1)
            self.assertEqual(arm["cancels_fail_closed"], 2)  # tokB vanished at t+10s and again at t+80s
            self.assertEqual(arm["sample_fills"][0]["token_id"], "tokA")
            self.assertEqual(arm["sample_fills"][0]["time_to_fill_secs"], 20.0)
            h300 = arm["horizons"]["300s"]
            self.assertEqual(h300["resolved_count"], 1)
            self.assertGreater(h300["mean_liq_markout_bps"], 600.0)
            self.assertEqual(h300["illiquid_or_missing_count"], 0)
            self.assertFalse(arm["executable"])

    def test_refuses_illiquid_horizon_exit_and_flags_downside_vrp_hedge_requirement(self) -> None:
        t0 = 1_798_280_000_000
        prev = "0" * 64
        frames = []
        # Downside one-touch BUY_YES fills at t+10s, then at t+310s has only 1 share bid depth -> illiquid exit!
        seq = [
            (0, [_leg("tokD", payoff_type="one_touch_down", bb=0.30, ba=0.32, deribit_fair=0.38, side="BUY_YES", maker_edge_bps=700.0)]),
            (10_000, [_leg("tokD", payoff_type="one_touch_down", bb=0.28, ba=0.29, deribit_fair=0.38, side="BUY_YES", maker_edge_bps=700.0)]),
            (310_000, [{
                **_leg("tokD", payoff_type="one_touch_down", bb=0.35, ba=0.37, deribit_fair=0.38, side="BUY_YES", maker_edge_bps=200.0),
                "bids": [[0.35, 1.0]],  # < 25 shares clip!
            }]),
        ]
        for dt_ms, legs in seq:
            f = _mk_vol_frame(t0 + dt_ms, prev, legs)
            prev = f["frame_sha256"]
            frames.append(f)

        with tempfile.TemporaryDirectory() as tmp:
            tp = Path(tmp) / "surface_tape.jsonl"
            tp.write_text("\n".join(json.dumps(r) for r in frames) + "\n", encoding="utf-8")
            rep = replay_crypto_vol_tape(tp, min_edge_bps=150.0, clip_shares=25.0, min_samples=1)
            arm = rep["arms"]["downside_skew_buy_yes_unhedged"]
            self.assertTrue(arm["requires_deribit_put_hedge_for_pure_arb"])
            self.assertEqual(arm["fills_count"], 1)
            self.assertEqual(arm["horizons"]["300s"]["resolved_count"], 0)
            self.assertEqual(arm["horizons"]["300s"]["illiquid_or_missing_count"], 1)
            self.assertEqual(arm["verdict"], "UNEVALUABLE_ILLIQUID_OR_MISSING_EXIT")

    def test_tampered_tape_fails_closed(self) -> None:
        t0 = 1_798_280_000_000
        f = _mk_vol_frame(t0, "0" * 64, [_leg("tokA")])
        f["max_spot_move_bps"] = 999.0  # tamper without updating hash!
        with tempfile.TemporaryDirectory() as tmp:
            tp = Path(tmp) / "tampered.jsonl"
            tp.write_text(json.dumps(f) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                replay_crypto_vol_tape(tp)

    def test_control_side_is_causal_and_horizon_recovers_within_tolerance_window(self) -> None:
        t0 = 1_798_280_000_000
        # Digital leg fills at t+10s, is missing at exact t+310s (300s), then recovers valid book at t+320s (within 90s tol)
        base_seq = [
            (0, [_leg("tok_dig_z", payoff_type="european_digital", bb=0.49, ba=0.51, deribit_fair=0.55, side="BUY_YES", maker_edge_bps=500.0)]),
            (10_000, [_leg("tok_dig_z", payoff_type="european_digital", bb=0.47, ba=0.48, deribit_fair=0.55, side="BUY_YES", maker_edge_bps=500.0)]),
            (310_000, []),  # missing at exact 300s horizon
            (320_000, [_leg("tok_dig_z", payoff_type="european_digital", bb=0.54, ba=0.56, deribit_fair=0.55, side="BUY_YES", maker_edge_bps=50.0)]),
        ]
        # Adding an unrelated token `aaa_future_tok` at t+400s MUST NOT change `naive_control_digital_blind` historical fills!
        ext_seq = base_seq + [
            (400_000, [_leg("aaa_future_tok", payoff_type="one_touch_up", bb=0.30, ba=0.32)]),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            def _write(name: str, seq: list) -> Path:
                prev = "0" * 64
                out = []
                for dt, legs in seq:
                    f = _mk_vol_frame(t0 + dt, prev, legs)
                    prev = f["frame_sha256"]
                    out.append(f)
                p = Path(tmp) / name
                p.write_text("\n".join(json.dumps(r) for r in out) + "\n", encoding="utf-8")
                return p

            r1 = replay_crypto_vol_tape(_write("base.jsonl", base_seq), min_edge_bps=150.0, min_samples=1)
            r2 = replay_crypto_vol_tape(_write("ext.jsonl", ext_seq), min_edge_bps=150.0, min_samples=1)
            # Horizon recovered at t+320s (310s after fill at t+10s, within 90s tolerance)
            h300 = r1["arms"]["european_digital_bl_maker"]["horizons"]["300s"]
            self.assertEqual(h300["resolved_count"], 1)
            self.assertEqual(h300["illiquid_or_missing_count"], 0)
            # Future token did NOT alter historical blind-control fills
            self.assertEqual(
                r1["arms"]["naive_control_digital_blind"]["fills_count"],
                r2["arms"]["naive_control_digital_blind"]["fills_count"],
            )


if __name__ == "__main__":
    unittest.main()
