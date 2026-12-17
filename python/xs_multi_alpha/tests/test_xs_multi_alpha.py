"""Comprehensive removal-sensitive unit tests for python/xs_multi_alpha (pure stdlib)."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
import tempfile
import unittest

from python.xs_multi_alpha.bybit_exec import (
    BybitV5LiveSmallBroker,
    ShadowBroker,
    build_rebalance_intents,
    format_decimal_clean,
    round_price_to_tick,
    round_qty_down,
)
from python.xs_multi_alpha.market_data import (
    DAY_MS,
    InstrumentMeta,
    LiveMarketSnapshot,
    compute_last_closed_utc_day_ms,
)
from python.xs_multi_alpha.risk import (
    ExecutionMode,
    LiveSmallEnvelope,
    OrderIntent,
    PositionState,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from python.xs_multi_alpha.runner import run_monitor_cycle, run_rebalance_cycle
from python.xs_multi_alpha.signals import DailySeries, compute_target_weights
from python.xs_multi_alpha.spec import (
    BYBIT_SYMBOL_MAP,
    CANON_40_SYMBOLS,
    DEFAULT_RISK_LIMITS,
    SPEC_VERSION,
    StrategyProfile,
    spec_sha256,
)


def _make_synthetic_snapshot(
    now_utc: datetime.datetime,
    n_syms: int = 30,
    n_days: int = 75,
) -> LiveMarketSnapshot:
    last_closed = compute_last_closed_utc_day_ms(now_utc)
    day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))
    syms = list(CANON_40_SYMBOLS[:n_syms])
    series = {}
    bbo = {}
    insts = {}
    rec_fr = {}
    for idx, sym in enumerate(syms):
        # Deterministic differentiated trends, volatilities, OI changes, and funding rates.
        drift = (idx - n_syms / 2.0) * 0.0018
        base_px = 10.0 + idx * 3.5
        closes = []
        highs = []
        ois = []
        fr_bb = []
        fr_bn = []
        px = base_px
        oi_val = 100_000.0 + idx * 5_000.0
        for d in range(n_days):
            wave = 0.015 * math.sin(0.35 * d + idx * 0.7)
            px = max(0.5, px * (1.0 + drift + wave))
            hi = px * (1.0 + 0.01 + 0.002 * (d % 5))
            oi_val = max(1000.0, oi_val * (1.0 + ((n_syms - idx) - n_syms / 2.0) * 0.0012))
            closes.append(px)
            highs.append(hi)
            ois.append(oi_val)
            # Negative funding for higher idx, positive for lower idx
            f_rate = (n_syms / 2.0 - idx) * 0.00004
            fr_bb.append(f_rate)
            fr_bn.append(f_rate * 0.9)
        series[sym] = DailySeries(
            symbol=sym,
            day_ts_ms=day_grid,
            high=tuple(highs),
            close=tuple(closes),
            oi_contracts=tuple(ois),
            fr_bybit_daily=tuple(fr_bb),
            fr_binance_daily=tuple(fr_bn),
        )
        mid = closes[-1]
        bbo[sym] = (mid * 0.9999, mid * 1.0001)  # 2bp spread
        insts[sym] = InstrumentMeta(
            symbol=sym,
            bybit_symbol=BYBIT_SYMBOL_MAP[sym],
            status="Trading",
            qty_step="0.01",
            min_order_qty=0.01,
            min_notional_usd=5.0,
            tick_size="0.001",
        )
        rec_fr[sym] = fr_bb[-1]
    return LiveMarketSnapshot(
        fetched_at_utc=now_utc,
        last_closed_day_ms=last_closed,
        series_by_symbol=series,
        live_bbo=bbo,
        instruments=insts,
        recent_funding_24h=rec_fr,
    )


def _valid_envelope(
    profile: StrategyProfile,
    now_utc: datetime.datetime,
    secret: str | None = None,
    **overrides: object,
) -> LiveSmallEnvelope:
    base = dict(
        envelope_id="env-test-001",
        mode=ExecutionMode.LIVE_SMALL.value,
        venue="bybit",
        account_id="bybit-main-small",
        profile=profile.value,
        spec_version=SPEC_VERSION,
        spec_sha256=spec_sha256(profile),
        expires_at_utc=(now_utc + datetime.timedelta(days=7)).isoformat(),
        max_nav_usd=5000.0,
        max_gross_leverage=1.0,
        max_single_coin_weight=0.12,
        max_order_usd=1000.0,
        max_slippage_bps=25.0,
        hmac_sha256=None,
    )
    base.update(overrides)
    env = LiveSmallEnvelope(**base)  # type: ignore[arg-type]
    if secret is not None:
        sig = hmac.new(secret.encode("utf-8"), env.canonical_payload_bytes(), hashlib.sha256).hexdigest()
        base["hmac_sha256"] = sig
        env = LiveSmallEnvelope(**base)  # type: ignore[arg-type]
    return env


class TestXsMultiAlpha(unittest.TestCase):
    def setUp(self) -> None:
        self.now = datetime.datetime(2026, 12, 17, 0, 10, tzinfo=datetime.timezone.utc)

    def test_shib_symbol_mapping_and_spec_hash_determinism(self) -> None:
        self.assertEqual(len(CANON_40_SYMBOLS), 40)
        self.assertEqual(BYBIT_SYMBOL_MAP["1000SHIBUSDT"], "SHIB1000USDT")
        self.assertEqual(BYBIT_SYMBOL_MAP["BTCUSDT"], "BTCUSDT")
        h1 = spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F)
        h2 = spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F)
        h_a = spec_sha256(StrategyProfile.MAIN_A_SIGNALNET_3F)
        self.assertEqual(h1, h2)
        self.assertNotEqual(h1, h_a)

    def test_closed_utc_day_causality(self) -> None:
        # At 2026-12-17 00:05 UTC, last CLOSED day must be 2026-12-16 00:00 UTC (never Dec 17!).
        now_early = datetime.datetime(2026, 12, 17, 0, 5, tzinfo=datetime.timezone.utc)
        now_late = datetime.datetime(2026, 12, 17, 23, 55, tzinfo=datetime.timezone.utc)
        expected = int(datetime.datetime(2026, 12, 16, 0, 0, tzinfo=datetime.timezone.utc).timestamp() * 1000)
        self.assertEqual(compute_last_closed_utc_day_ms(now_early), expected)
        self.assertEqual(compute_last_closed_utc_day_ms(now_late), expected)

    def test_signal_weights_dollar_neutral_caps_and_deadband(self) -> None:
        snap = _make_synthetic_snapshot(self.now, n_syms=32)
        res_a = compute_target_weights(
            snap.series_by_symbol, StrategyProfile.MAIN_A_SIGNALNET_3F, apply_deadband=False
        )
        self.assertEqual(res_a.signal_day_utc, "2026-12-16")
        self.assertEqual(res_a.valid_symbol_count, 32)
        long_sum = sum(w for w in res_a.target_weights.values() if w > 0.0)
        short_sum = sum(-w for w in res_a.target_weights.values() if w < 0.0)
        self.assertAlmostEqual(long_sum, 0.5, places=6)
        self.assertAlmostEqual(short_sum, 0.5, places=6)
        self.assertLessEqual(max(abs(w) for w in res_a.target_weights.values()), 0.10 + 1e-9)

        # Deadband must hold previous live weights when |delta_w| < 1%
        perturbed = {s: w + 0.004 for s, w in res_a.target_weights.items()}
        res_db = compute_target_weights(
            snap.series_by_symbol,
            StrategyProfile.MAIN_A_SIGNALNET_3F,
            prev_ema_weights_a=res_a.ema_weights_a,
            prev_live_weights=perturbed,
            apply_deadband=True,
        )
        for s, w in res_db.target_weights.items():
            # Gross normalization may scale slightly if perturbed gross > 1.0, check close match
            self.assertAlmostEqual(w, perturbed[s] / max(1.0, sum(abs(v) for v in perturbed.values())), places=3)

        # Main B hybrid obeys 1.0x gross and 12% single-coin hard cap
        res_b = compute_target_weights(
            snap.series_by_symbol, StrategyProfile.MAIN_B_ALLWEATHER_4F, apply_deadband=False
        )
        self.assertLessEqual(sum(abs(w) for w in res_b.target_weights.values()), 1.0 + 1e-6)
        self.assertLessEqual(max(abs(w) for w in res_b.target_weights.values()), 0.12 + 1e-9)

    def test_insufficient_universe_fails_closed(self) -> None:
        snap = _make_synthetic_snapshot(self.now, n_syms=20)  # < 24 minimum
        with self.assertRaises(ValueError):
            compute_target_weights(snap.series_by_symbol, StrategyProfile.MAIN_A_SIGNALNET_3F)

    def test_live_small_envelope_fail_closed_gates(self) -> None:
        prof = StrategyProfile.MAIN_B_ALLWEATHER_4F
        hmac_key = hashlib.sha256(b"monday-xs-unit-test-hmac-fixture").hexdigest()
        other_key = hashlib.sha256(b"monday-xs-wrong-hmac-fixture").hexdigest()
        good_env = _valid_envelope(prof, self.now, secret=hmac_key)

        # 1) Missing confirm_live_small flag -> rejected
        g1 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=good_env, confirm_live_small=False, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g1.validate_activation(self.now, 3000.0)

        # 2) Missing envelope -> rejected
        g2 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=None, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g2.validate_activation(self.now, 3000.0)

        # 3) Expired envelope -> rejected
        exp_env = _valid_envelope(prof, self.now, secret=hmac_key, expires_at_utc=(self.now - datetime.timedelta(minutes=1)).isoformat())
        g3 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=exp_env, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g3.validate_activation(self.now, 3000.0)

        # 4) Wrong spec_sha256 -> rejected
        bad_sha_env = _valid_envelope(prof, self.now, secret=hmac_key, spec_sha256="0" * 64)
        g4 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=bad_sha_env, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g4.validate_activation(self.now, 3000.0)

        # 5) NAV exceeds envelope max_nav_usd -> rejected (unless reduce-only exit)
        g5 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=good_env, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g5.validate_activation(self.now, 6000.0)
        g5.validate_activation(self.now, 6000.0, allow_nav_above_cap_for_reduce_only=True)

        # 6) Tampered HMAC signature -> rejected
        bad_sig = _valid_envelope(prof, self.now, secret=other_key)
        g6 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=bad_sig, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g6.validate_activation(self.now, 3000.0)

        # 7) Unsigned envelope or missing HMAC key -> rejected fail-closed!
        unsigned_env = _valid_envelope(prof, self.now, secret=None)
        g7 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=unsigned_env, confirm_live_small=True, hmac_secret=hmac_key)
        with self.assertRaises(RiskRejectionError):
            g7.validate_activation(self.now, 3000.0)
        g8 = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=good_env, confirm_live_small=True, hmac_secret="")
        with self.assertRaises(RiskRejectionError):
            g8.validate_activation(self.now, 3000.0)

        # 8) Valid signed envelope + confirm flag -> accepted
        g5.validate_activation(self.now, 3000.0)

        # 9) Shadow mode NEVER instantiates BybitV5LiveSmallBroker; disallowed hosts fail closed
        g_shadow = RiskGuard(ExecutionMode.SHADOW, prof)
        with self.assertRaises(RiskRejectionError):
            BybitV5LiveSmallBroker(g_shadow)
        with self.assertRaises(RiskRejectionError):
            BybitV5LiveSmallBroker(g5, base_url="http://api.bybit.com")
        with self.assertRaises(RiskRejectionError):
            BybitV5LiveSmallBroker(g5, base_url="https://evil.example.com")

    def test_pre_trade_stale_slippage_order_size_and_pause_gates(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-pretrade-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, max_order_usd=400.0, max_slippage_bps=20.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        st = RuntimeState(mode=ExecutionMode.LIVE_SMALL.value, profile=prof.value, equity_usd=3000.0)

        good_order = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.003, 300.0, 100000.0, 99990.0, 100010.0, False, "daily_rebalance")
        guard.validate_rebalance_batch(st, {"BTCUSDT": 0.10}, [good_order], data_age_sec=10.0, valid_symbol_count=30, now_utc=self.now)

        # Stale data > 900s -> rejected
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(st, {"BTCUSDT": 0.10}, [good_order], data_age_sec=901.0, valid_symbol_count=30, now_utc=self.now)

        # Order size > envelope max_order_usd -> rejected
        big_order = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.005, 500.0, 100000.0, 99990.0, 100010.0, False, "daily_rebalance")
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(st, {"BTCUSDT": 0.10}, [big_order], data_age_sec=10.0, valid_symbol_count=30, now_utc=self.now)

        # Wide spread > 20bp -> rejected
        wide_order = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.003, 300.0, 100000.0, 99800.0, 100200.0, False, "daily_rebalance")
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(st, {"BTCUSDT": 0.10}, [wide_order], data_age_sec=10.0, valid_symbol_count=30, now_utc=self.now)

        # Paused runtime -> rejected (never auto-resumes!)
        st.paused = True
        st.pause_reason = "kill_switch"
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(st, {"BTCUSDT": 0.10}, [good_order], data_age_sec=10.0, valid_symbol_count=30, now_utc=self.now)

    def test_intraday_risk_sentinel_coin_stop_halve_and_kill_switch_latch(self) -> None:
        guard = RiskGuard(ExecutionMode.SHADOW, StrategyProfile.MAIN_A_SIGNALNET_3F)

        # 1) Single-coin 25% intraday short squeeze stop -> reduce-only buy for that coin only
        st = RuntimeState(
            equity_usd=10000.0,
            peak_equity_usd=10000.0,
            day_peak_equity_usd=10000.0,
            positions={
                "SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", -5.0, 100.0, 100.0, 100.0),  # -$500 short (5% NAV)
                "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.01, 50000.0, 50000.0, 50000.0),
            },
        )
        # SOL squeezes +26% -> -$130 (-1.3% equity, below 5% breaker, above 25% coin stop!)
        dec1 = guard.evaluate_intraday_risk(st, {"SOLUSDT": (125.9, 126.1), "BTCUSDT": (49995.0, 50005.0)})
        self.assertEqual(dec1.action, "single_coin_stop")
        self.assertEqual(dec1.triggered_symbols, ("SOLUSDT",))
        self.assertFalse(dec1.latch_pause)
        self.assertTrue(dec1.reduce_only_intents[0].reduce_only)
        self.assertEqual(dec1.reduce_only_intents[0].side, "Buy")
        self.assertAlmostEqual(dec1.reduce_only_intents[0].delta_qty, 5.0)

        # 2) Portfolio -6% intraday drawdown -> emergency_halve (50% reduce-only across open positions)
        st2 = RuntimeState(
            equity_usd=10000.0,
            peak_equity_usd=10000.0,
            day_peak_equity_usd=10000.0,
            positions={
                "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.1, 50000.0, 50000.0, 50000.0),
                "ETHUSDT": PositionState("ETHUSDT", "ETHUSDT", -2.0, 2500.0, 2500.0, 2500.0),
            },
        )
        # BTC drops 6% (-$300) and ETH rises 6% (-$300) -> -$600 (-6.0% DD)
        dec2 = guard.evaluate_intraday_risk(st2, {"BTCUSDT": (46995.0, 47005.0), "ETHUSDT": (2649.5, 2650.5)})
        self.assertEqual(dec2.action, "emergency_halve")
        self.assertFalse(dec2.latch_pause)
        self.assertEqual(len(dec2.reduce_only_intents), 2)
        for o in dec2.reduce_only_intents:
            self.assertTrue(o.reduce_only)

        # 3) Portfolio -11% intraday drawdown -> kill_switch_flatten + latch_pause=True!
        dec3 = guard.evaluate_intraday_risk(st2, {"BTCUSDT": (44495.0, 44505.0), "ETHUSDT": (2774.5, 2775.5)})
        self.assertEqual(dec3.action, "kill_switch_flatten")
        self.assertTrue(dec3.latch_pause)
        self.assertIsNotNone(dec3.pause_reason)
        self.assertEqual(len(dec3.reduce_only_intents), 2)

    def test_decimal_rounding_helpers(self) -> None:
        self.assertEqual(round_qty_down(0.1299, "0.01"), 0.12)
        self.assertEqual(format_decimal_clean(0.1299, "0.01"), "0.12")
        self.assertEqual(round_price_to_tick(100.0056, "0.01", "Buy"), 100.00)
        self.assertEqual(round_price_to_tick(100.0056, "0.01", "Sell"), 100.01)

    def test_end_to_end_shadow_rebalance_idempotency_and_kill_switch(self) -> None:
        snap = _make_synthetic_snapshot(self.now, n_syms=32)
        with tempfile.TemporaryDirectory() as td:
            r1 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                initial_nav_usd=5000.0,
                snapshot=snap,
                now_utc=self.now,
            )
            self.assertEqual(r1["event"], "rebalance_executed")
            self.assertGreater(r1["orders_submitted"], 15)
            self.assertLessEqual(r1["target_long_gross"] + r1["target_short_gross"], 1.0 + 1e-4)

            # Second run on same UTC day must skip idempotently WITHOUT double-accruing funding!
            r2 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                initial_nav_usd=5000.0,
                snapshot=snap,
                now_utc=self.now + datetime.timedelta(minutes=15),
            )
            self.assertEqual(r2["event"], "rebalance_skipped_idempotent")
            self.assertAlmostEqual(r2["equity_usd"], r1["equity_usd"], places=4)

            # Monitor under normal market -> action == ok
            m1 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                live_bbo=snap.live_bbo,
                now_utc=self.now + datetime.timedelta(hours=1),
            )
            self.assertEqual(m1["action"], "ok")
            self.assertFalse(m1["paused"])

            # Simulate catastrophic -15% adverse move across ALL held positions -> kill-switch latches pause!
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_now = RuntimeState.from_dict(json.load(f))
            crash_bbo = {}
            for sym, pos in st_now.positions.items():
                bad_mid = pos.last_mark_price * (0.85 if pos.qty > 0.0 else 1.15)
                crash_bbo[sym] = (bad_mid * 0.9999, bad_mid * 1.0001)
            m2 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                live_bbo=crash_bbo,
                now_utc=self.now + datetime.timedelta(hours=2),
            )
            self.assertEqual(m2["action"], "kill_switch_flatten")
            self.assertTrue(m2["paused"])

            # Subsequent rebalance MUST fail closed because paused state is latched!
            with self.assertRaises(RiskRejectionError):
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                    initial_nav_usd=5000.0,
                    snapshot=snap,
                    force_same_day=True,
                    now_utc=self.now + datetime.timedelta(days=1),
                )


if __name__ == "__main__":
    unittest.main()
