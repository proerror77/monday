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
from unittest import mock

from python.xs_multi_alpha import envelope as envelope_mod
from python.xs_multi_alpha import market_data as md_mod
from python.xs_multi_alpha import runner as runner_mod
from python.xs_multi_alpha.bybit_exec import (
    BybitV5LiveSmallBroker,
    PostOnlyChasePolicy,
    ShadowBroker,
    build_rebalance_intents,
    compute_post_rebalance_weights,
    format_decimal_clean,
    round_price_to_tick,
    round_qty_down,
    split_intents_to_max_order_usd,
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

    def test_cap_constrained_ties_preserve_exact_dollar_neutrality(self) -> None:
        # 24 identical prices, 23 tied funding rates and 1 outlier -> 1 symbol vs 23 symbols.
        # Single-coin 10% cap limits the 1-symbol side to 0.10, so the other side MUST also cap at 0.10 (net = 0.0).
        last_closed = compute_last_closed_utc_day_ms(self.now)
        n_days = 75
        day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))
        closes = tuple(100.0 * (1.0 + 0.02 * math.sin(0.5 * d)) for d in range(n_days))
        highs = tuple(c * 1.01 for c in closes)
        ois = tuple(10000.0 for _ in range(n_days))
        series = {}
        for idx, sym in enumerate(CANON_40_SYMBOLS[:24]):
            fr_val = 0.001 if idx == 0 else -0.0001
            series[sym] = DailySeries(
                symbol=sym,
                day_ts_ms=day_grid,
                high=highs,
                close=closes,
                oi_contracts=ois,
                fr_bybit_daily=tuple(fr_val for _ in range(n_days)),
                fr_binance_daily=tuple(fr_val for _ in range(n_days)),
            )
        res = compute_target_weights(series, StrategyProfile.SOLO_CARRY7D, apply_deadband=False)
        long_sum = sum(w for w in res.target_weights.values() if w > 0.0)
        short_sum = sum(-w for w in res.target_weights.values() if w < 0.0)
        self.assertAlmostEqual(long_sum, short_sum, places=8)
        self.assertAlmostEqual(long_sum, 0.10, places=6)
        self.assertAlmostEqual(long_sum - short_sum, 0.0, places=8)

    def test_shadow_emergency_exit_books_mark_to_fill_pnl_and_preserves_mark(self) -> None:
        sb = ShadowBroker()
        st = RuntimeState(
            equity_usd=1000.0,
            peak_equity_usd=1000.0,
            day_peak_equity_usd=1000.0,
            positions={"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", 10.0, 100.0, 100.0, 100.0)},
        )
        # Full emergency close at bid=99 (mark=100) must deduct $10 slippage + 5.5bp fee!
        full_exit = OrderIntent(
            "SOLUSDT", "SOLUSDT", "Sell", 10.0, 1000.0, 100.0, 99.0, 101.0, True, "single_coin_hard_stop_26.0pct"
        )
        sb.execute_intents(st, [full_exit], self.now)
        expected_fee = (10.0 * 99.0) * (5.5 / 1e4)
        self.assertAlmostEqual(st.equity_usd, 1000.0 - 10.0 - expected_fee, places=6)
        self.assertAlmostEqual(st.positions["SOLUSDT"].qty, 0.0)

        # Partial emergency halve (sell 5 of 10 at bid=99) deducts $5 + fee and keeps remaining last_mark_price=100!
        st2 = RuntimeState(
            equity_usd=1000.0,
            peak_equity_usd=1000.0,
            day_peak_equity_usd=1000.0,
            positions={"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", 10.0, 100.0, 100.0, 100.0)},
        )
        half_exit = OrderIntent(
            "SOLUSDT", "SOLUSDT", "Sell", 5.0, 500.0, 100.0, 99.0, 101.0, True, "portfolio_emergency_halve_5pct"
        )
        sb.execute_intents(st2, [half_exit], self.now)
        expected_fee2 = (5.0 * 99.0) * (5.5 / 1e4)
        self.assertAlmostEqual(st2.equity_usd, 1000.0 - 5.0 - expected_fee2, places=6)
        self.assertAlmostEqual(st2.positions["SOLUSDT"].qty, 5.0)
        self.assertAlmostEqual(st2.positions["SOLUSDT"].last_mark_price, 100.0)

    def test_missing_funding_stays_nan_and_fails_closed(self) -> None:
        last_closed = compute_last_closed_utc_day_ms(self.now)
        day_grid = tuple(last_closed - (74 - i) * DAY_MS for i in range(75))

        def fake_get(url: str, **_: object) -> object:
            if "/v5/market/kline" in url:
                return {"retCode": 0, "result": {"list": [[str(t), "10", "11", "9", "10.5", "1", "10"] for t in day_grid]}}
            if "/v5/market/open-interest" in url:
                return {"retCode": 0, "result": {"list": [{"timestamp": str(t), "openInterest": "1000"} for t in day_grid]}}
            # Both funding endpoints fail -> return None!
            return None

        with mock.patch.object(md_mod, "_http_get_json", side_effect=fake_get):
            _, ds, last_fr = md_mod._fetch_one_symbol_history("BTCUSDT", "BTCUSDT", "BTCUSDT", day_grid)
        self.assertTrue(math.isnan(last_fr))
        self.assertTrue(all(math.isnan(x) for x in ds.fr_bybit_daily))
        self.assertTrue(all(math.isnan(x) for x in ds.fr_binance_daily))

        # Shadow mark_to_market must fail closed on NaN funding for a held position!
        sb = ShadowBroker()
        st = RuntimeState(
            equity_usd=5000.0,
            positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.01, 50000.0, 50000.0, 50000.0)},
        )
        with self.assertRaises(RiskRejectionError):
            sb.mark_to_market(st, {"BTCUSDT": (49995.0, 50005.0)}, {"BTCUSDT": float("nan")})

    def test_untradable_existing_position_included_in_post_rebalance_risk_check(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        guard = RiskGuard(ExecutionMode.SHADOW, prof)
        # Stuck untradable existing position takes 0.90x of equity; new intent adds 0.20x -> post gross 1.10x > 1.0x!
        st = RuntimeState(
            equity_usd=1000.0,
            positions={"STUCKUSDT": PositionState("STUCKUSDT", "STUCKUSDT", 9.0, 100.0, 100.0, 100.0)},
        )
        new_intent = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.002, 200.0, 100000.0, 99990.0, 100010.0, False, "daily_rebalance")
        post_w = compute_post_rebalance_weights(st, [new_intent], {"BTCUSDT": (99990.0, 100010.0)})
        self.assertAlmostEqual(post_w["STUCKUSDT"], 0.90, places=6)
        self.assertAlmostEqual(post_w["BTCUSDT"], 0.20, places=6)
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(
                state=st,
                target_weights={"BTCUSDT": 0.10, "ETHUSDT": -0.10},
                intents=[new_intent],
                data_age_sec=5.0,
                valid_symbol_count=30,
                now_utc=self.now,
                post_rebalance_weights=post_w,
            )

    def test_stale_snapshot_rejected_against_current_clock(self) -> None:
        real_now = datetime.datetime.now(tz=datetime.timezone.utc)
        stale_snap = _make_synthetic_snapshot(real_now - datetime.timedelta(seconds=950), n_syms=30)
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(RiskRejectionError):
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                    initial_nav_usd=5000.0,
                    snapshot=stale_snap,
                    now_utc=None,
                )

    def test_live_small_account_binding_cancel_split_ioc_and_daily_reset(self) -> None:
        prof = StrategyProfile.MAIN_B_ALLWEATHER_4F
        hmac_key = hashlib.sha256(b"monday-xs-live-small-e2e-fixture").hexdigest()
        env = _valid_envelope(
            prof,
            self.now,
            secret=hmac_key,
            account_id="uid-acct-A",
            max_nav_usd=5000.0,
            max_order_usd=100.0,
            max_slippage_bps=25.0,
        )
        snap = _make_synthetic_snapshot(self.now, n_syms=30)

        api_calls: list[tuple[str, str, str]] = []
        mock_state = {
            "user_id": "uid-acct-B",  # Deliberately mismatched first!
            "open_orders": [{"orderId": "old-po-1", "symbol": "BTCUSDT"}],
            "equity": 4000.0,
            "positions": [],
            "order_fills": {},
            "next_oid": 1,
        }

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            api_calls.append((method, path, body_or_query))
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": mock_state["user_id"]}}
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    oid = body_or_query.split("orderId=")[1].split("&")[0]
                    q = mock_state["order_fills"].get(oid, 0.0)
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": str(q)}]}}
                return {"retCode": 0, "result": {"list": list(mock_state["open_orders"]), "nextPageCursor": ""}}
            if path == "/v5/order/cancel-all":
                mock_state["open_orders"].clear()
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": str(mock_state["equity"])}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": list(mock_state["positions"])}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                oid = f"live-{mock_state['next_oid']}"
                mock_state["next_oid"] += 1
                mock_state["order_fills"][oid] = float(body["qty"])
                return {"retCode": 0, "result": {"orderId": oid}}
            raise AssertionError(f"unexpected endpoint: {method} {path}")

        env_vars = {
            "MONDAY_ENVELOPE_HMAC_KEY": hmac_key,
            "BYBIT_API_KEY": "fixture_key",
            "BYBIT_API_SECRET": "fixture_sig",
        }
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                # 1) Mismatched Bybit userID must fail closed BEFORE any cancel or order!
                with self.assertRaises(RiskRejectionError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        initial_nav_usd=9999.0,  # Different from live equity 4000; must not block or corrupt peak!
                        snapshot=snap,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                self.assertEqual(len(mock_state["open_orders"]), 1)

                # 2) Matching userID succeeds: cancels open orders first, slices <= $100, resets daily refs!
                mock_state["user_id"] = "uid-acct-A"
                api_calls.clear()
                rec = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=9999.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(rec["event"], "rebalance_executed")
                self.assertEqual(rec["cancelled_open_orders"], 1)
                self.assertEqual(rec["equity_usd"], 4000.0)
                # Every submitted order must obey max_order_usd = $100!
                create_bodies = [json.loads(b) for m, p, b in api_calls if p == "/v5/order/create"]
                self.assertGreater(len(create_bodies), 15)
                for b in create_bodies:
                    self.assertEqual(b["orderType"], "Limit")
                    self.assertEqual(b["timeInForce"], "PostOnly")
                    self.assertLessEqual(float(b["qty"]) * float(b["price"]), 100.0 + 1e-4)

                # Verify first init set day_peak_equity_usd == reconciled 4000.0 (NOT 9999.0!)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_saved = RuntimeState.from_dict(json.load(f))
                self.assertAlmostEqual(st_saved.day_peak_equity_usd, 4000.0)
                self.assertFalse(st_saved.halved_today)

                # 3) LiveSmall monitor: oversized single-coin stop must cancel open orders, split to <= $100,
                #    use slippage-capped IOC Limit (NEVER Market), and NOT set stopped_today on partial fill!
                st_saved.positions["SOLUSDT"] = PositionState("SOLUSDT", "SOLUSDT", -3.0, 100.0, 100.0, 100.0)
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_saved.to_dict(), f)
                mock_state["open_orders"] = [{"orderId": "resting-sol", "symbol": "SOLUSDT"}]
                mock_state["positions"] = [{"symbol": "SOLUSDT", "side": "Sell", "size": "3.0", "avgPrice": "100", "markPrice": "126"}]
                mock_state["equity"] = 3922.0
                api_calls.clear()

                # Simulate partial fill (position still 1.5 remaining after IOC exits!)
                m_partial = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"SOLUSDT": (125.95, 126.05)},
                    instruments={"SOLUSDT": snap.instruments["SOLUSDT"]},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(hours=1),
                )
                self.assertEqual(m_partial["action"], "single_coin_stop")
                self.assertEqual(m_partial["cancelled_open_orders"], 1)
                self.assertIn("SOLUSDT", m_partial["residual_positions"])
                stop_orders = [json.loads(b) for m, p, b in api_calls if p == "/v5/order/create"]
                self.assertGreaterEqual(len(stop_orders), 4)  # $378 split into <= $100 slices
                for b in stop_orders:
                    self.assertEqual(b["orderType"], "Limit")
                    self.assertEqual(b["timeInForce"], "IOC")
                    self.assertTrue(b["reduceOnly"])
                    self.assertLessEqual(float(b["qty"]) * float(b["price"]), 100.0 + 1e-4)
                    self.assertLessEqual(float(b["price"]), 126.0 * (1.0 + 25.0 / 1e4) + 1e-6)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_after_partial = RuntimeState.from_dict(json.load(f))
                # Because residual position remained, stopped_today MUST still be False!
                self.assertFalse(st_after_partial.positions["SOLUSDT"].stopped_today)

                # 4) Next day's LiveSmall rebalance resets halved_today=False and day_peak_equity_usd!
                st_after_partial.halved_today = True
                st_after_partial.day_peak_equity_usd = 4500.0
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_after_partial.to_dict(), f)
                mock_state["positions"] = []
                mock_state["equity"] = 3950.0
                snap_next = _make_synthetic_snapshot(self.now + datetime.timedelta(days=1), n_syms=30)
                rec2 = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap_next,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(days=1),
                )
                self.assertEqual(rec2["event"], "rebalance_executed")
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_reset = RuntimeState.from_dict(json.load(f))
                self.assertFalse(st_reset.halved_today)
                self.assertAlmostEqual(st_reset.day_peak_equity_usd, 3950.0)

    def test_balanced_slicing_preserves_min_notional_and_rejects_impossible_split(self) -> None:
        # Codex exact example: price=1, qty_step=1, min_notional=5, max_order_usd=10, qty=11 -> [6, 5] (NOT [9, 2]!).
        inst = InstrumentMeta("TESTUSDT", "TESTUSDT", "Trading", "1", 1.0, 5.0, "0.01")
        intent = OrderIntent("TESTUSDT", "TESTUSDT", "Buy", 11.0, 11.0, 1.0, 0.999, 1.001, False, "daily_rebalance")
        slices = split_intents_to_max_order_usd([intent], {"TESTUSDT": inst}, max_order_usd=10.0)
        self.assertEqual([s.delta_qty for s in slices], [6.0, 5.0])
        for s in slices:
            self.assertGreaterEqual(s.notional_usd, 5.0)
            self.assertLessEqual(s.notional_usd, 10.0)

        # Impossible split: min_notional=6, max_order_usd=10, qty=11 -> 2 slices cannot both be >= $6 -> fail closed!
        inst_hard = InstrumentMeta("TESTUSDT", "TESTUSDT", "Trading", "1", 1.0, 6.0, "0.01")
        with self.assertRaises(RiskRejectionError):
            split_intents_to_max_order_usd([intent], {"TESTUSDT": inst_hard}, max_order_usd=10.0)

    def test_latched_pause_keeps_flattening_residual_positions_even_after_bounce(self) -> None:
        guard = RiskGuard(ExecutionMode.SHADOW, StrategyProfile.MAIN_A_SIGNALNET_3F)
        # Previously paused by kill-switch with residual position; price bounced so DD is only 2% and halved_today=True!
        st = RuntimeState(
            equity_usd=9800.0,
            peak_equity_usd=10000.0,
            day_peak_equity_usd=10000.0,
            paused=True,
            pause_reason="intraday_dd_11.00pct_exceeded_10.0pct",
            halved_today=True,
            positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.05, 50000.0, 50000.0, 50000.0)},
        )
        dec = guard.evaluate_intraday_risk(st, {"BTCUSDT": (49995.0, 50005.0)})
        self.assertEqual(dec.action, "kill_switch_flatten")
        self.assertTrue(dec.latch_pause)
        self.assertEqual(dec.triggered_symbols, ("BTCUSDT",))
        self.assertAlmostEqual(dec.reduce_only_intents[0].delta_qty, 0.05)

    def test_shadow_same_day_skip_persists_observed_peak_for_monitor_dd(self) -> None:
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        with tempfile.TemporaryDirectory() as td:
            run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=1000.0,
                snapshot=snap,
                now_utc=self.now,
            )
            # Replace with one simple long position (qty=1 @ mark=100, eq=1000) to test exact peak persistence.
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st = RuntimeState.from_dict(json.load(f))
            st.equity_usd = 1000.0
            st.peak_equity_usd = 1000.0
            st.day_peak_equity_usd = 1000.0
            st.positions = {"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0)}
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st.to_dict(), f)

            # Same-day skipped rebalance observes BTC @ 200 -> equity=1100 -> peak=1100 MUST be persisted!
            snap_hi = LiveMarketSnapshot(
                fetched_at_utc=self.now + datetime.timedelta(minutes=5),
                last_closed_day_ms=snap.last_closed_day_ms,
                series_by_symbol=snap.series_by_symbol,
                live_bbo={**snap.live_bbo, "BTCUSDT": (199.99, 200.01)},
                instruments=snap.instruments,
                recent_funding_24h=snap.recent_funding_24h,
            )
            r_skip = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=1000.0,
                snapshot=snap_hi,
                now_utc=self.now + datetime.timedelta(minutes=5),
            )
            self.assertEqual(r_skip["event"], "rebalance_skipped_idempotent")
            self.assertAlmostEqual(r_skip["equity_usd"], 1100.0, places=2)

            # Subsequent monitor sees BTC @ 140 -> eq=1040 -> DD = (1100-1040)/1100 = 5.45% >= 5% -> emergency_halve!
            m_dd = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                live_bbo={"BTCUSDT": (139.99, 140.01)},
                now_utc=self.now + datetime.timedelta(minutes=10),
            )
            self.assertEqual(m_dd["action"], "emergency_halve")

    def test_live_small_worst_case_partial_fill_defers_increases_and_saves_new_coin_stop_ref(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-reduce-first-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-rf", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)

        # Existing live positions already occupy ~1.0x gross on coins whose weights will rotate.
        # Compute target weights first to pick a coin getting a NEW short so we can also test persisted daily_ref_prices!
        sig = compute_target_weights(snap.series_by_symbol, prof, apply_deadband=False)
        new_short_sym = min(sig.target_weights.items(), key=lambda kv: kv[1])[0]
        new_short_mid = 0.5 * (snap.live_bbo[new_short_sym][0] + snap.live_bbo[new_short_sym][1])

        # Hold 10 valid 10% positions (1.0x total gross, each <= 12% cap) with opposite sign to target ->
        # rotating simultaneously would push worst-case partial-fill gross > 1.0x!
        rot_syms = [s for s in CANON_40_SYMBOLS[:10] if s != new_short_sym]
        live_pos = []
        for s in rot_syms:
            m_px = 0.5 * (snap.live_bbo[s][0] + snap.live_bbo[s][1])
            opp_side = "Sell" if sig.target_weights.get(s, 0.0) >= 0.0 else "Buy"
            live_pos.append(
                {
                    "symbol": BYBIT_SYMBOL_MAP[s],
                    "side": opp_side,
                    "size": f"{(4000.0 / len(rot_syms)) / m_px:.4f}",
                    "avgPrice": str(m_px),
                    "markPrice": str(m_px),
                }
            )
        submitted: list[dict] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-rf"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "1.0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": list(live_pos)}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                submitted.append(body)
                return {"retCode": 0, "result": {"orderId": f"rf-{len(submitted)}"}}
            raise AssertionError(f"unexpected endpoint: {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                rec = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                # Must defer increases and submit ONLY reduce-only orders in phase 1!
                self.assertEqual(rec["event"], "rebalance_partial_reduce_first")
                self.assertGreater(rec["deferred_increase_orders"], 0)
                self.assertGreater(len(submitted), 0)
                self.assertTrue(all(b["reduceOnly"] for b in submitted))

                # Now simulate new_short_sym filling at rebalance mid, then squeezing +26% before first monitor!
                live_pos.clear()
                live_pos.append(
                    {
                        "symbol": BYBIT_SYMBOL_MAP[new_short_sym],
                        "side": "Sell",
                        "size": "1.0",
                        "avgPrice": str(new_short_mid * 1.26),  # Even if exchange mark/avg already moved, daily_ref_prices wins!
                        "markPrice": str(new_short_mid * 1.26),
                    }
                )
                squeeze_px = new_short_mid * 1.26
                m_stop = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={new_short_sym: (squeeze_px * 0.9999, squeeze_px * 1.0001)},
                    instruments={new_short_sym: snap.instruments[new_short_sym]},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=30),
                )
                self.assertEqual(m_stop["action"], "single_coin_stop")
                self.assertEqual(m_stop["triggered_symbols"], [new_short_sym])

    def test_submit_orders_rechecks_envelope_expiry_before_every_order(self) -> None:
        prof = StrategyProfile.MAIN_B_ALLWEATHER_4F
        hmac_key = hashlib.sha256(b"monday-xs-expiry-midbatch-fixture").hexdigest()
        env = _valid_envelope(
            prof,
            self.now,
            secret=hmac_key,
            account_id="uid-exp",
            expires_at_utc=(self.now + datetime.timedelta(seconds=30)).isoformat(),
            max_nav_usd=5000.0,
            max_order_usd=1000.0,
        )
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.001", 0.001, 5.0, "0.1")
        o1 = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.002, 200.0, 100000.0, 99995.0, 100005.0, False, "daily_rebalance")
        o2 = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.002, 200.0, 100000.0, 99995.0, 100005.0, False, "daily_rebalance")

        # Clock ticks past expiry right after order 1 is created!
        ticks = iter(
            [
                self.now,  # batch check
                self.now + datetime.timedelta(seconds=5),  # order 1 check -> valid
                self.now + datetime.timedelta(seconds=35),  # order 2 check -> EXPIRED!
            ]
        )
        sent = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-exp"}}
            if path == "/v5/order/create":
                sent.append(body_or_query)
                return {"retCode": 0, "result": {"orderId": f"exp-{len(sent)}"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            broker = BybitV5LiveSmallBroker(guard)
            with self.assertRaises(RiskRejectionError):
                broker.submit_orders([o1, o2], {"BTCUSDT": inst}, now_utc=None, nav_usd=4000.0, clock=lambda: next(ticks))
        # Order 1 sent while valid; Order 2 blocked fail-closed after expiry!
        self.assertEqual(len(sent), 1)

    def test_kill_switch_persists_paused_before_failing_exchange_exit(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-kill-persist-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-kp", max_nav_usd=5000.0, max_order_usd=1000.0)
        inst = InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.001", 0.001, 5.0, "0.1")

        def failing_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-kp"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3500.0"}]}}  # -12.5% from 4000 peak!
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "side": "Buy", "size": "0.05", "avgPrice": "50000", "markPrice": "44000"}]}}
            if path == "/v5/order/realtime":
                return {"retCode": 0, "result": {"list": [{"orderId": "o1", "symbol": "BTCUSDT"}], "nextPageCursor": ""}}
            if path == "/v5/order/cancel-all":
                raise RuntimeError("simulated exchange 503 during kill-switch cancel")
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=failing_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.05, 50000.0, 50000.0, 50000.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                with self.assertRaises(RuntimeError):
                    run_monitor_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        live_bbo={"BTCUSDT": (43995.0, 44005.0)},
                        instruments={"BTCUSDT": inst},
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                # Even though exchange exit failed, paused=True MUST already be durably persisted on disk!
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_disk = RuntimeState.from_dict(json.load(f))
                self.assertTrue(st_disk.paused)
                self.assertIsNotNone(st_disk.pause_reason)

    def test_live_small_same_day_rebalance_preserves_stop_baseline_and_separates_unfilled_orders(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-sameday-ref-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-sd", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_day = datetime.datetime.fromtimestamp(snap.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc).strftime("%Y-%m-%d")

        live_pos = [{"symbol": "SOLUSDT", "side": "Sell", "size": "1.0", "avgPrice": "100.0", "markPrice": "126.0"}]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-sd"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    # Resting PostOnly rebalance orders remain unfilled ("New", cumExecQty="0")!
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": list(live_pos)}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "po-unfilled-1"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                # Seed same-day state with SOLUSDT short at day_ref_price=100.0
                st_seed = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    daily_refs_day_utc=snap_day,
                    daily_ref_prices={"SOLUSDT": 100.0},
                    positions={"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", -1.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_seed.to_dict(), f)

                # Same-day --force-same-day rebalance sees SOL mark=126; must preserve day_ref_price=100.0
                # AND must NOT count unfilled resting PostOnly orders as fills or turnover!
                rec = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    force_same_day=True,
                    now_utc=self.now,
                )
                self.assertGreater(rec["orders_submitted"], 0)
                self.assertEqual(rec["confirmed_fills_count"], 0)
                self.assertEqual(rec["fills"], [])
                self.assertEqual(rec["turnover_one_way"], 0.0)
                self.assertEqual(len(rec["submitted_orders"]), rec["orders_submitted"])

                # Subsequent monitor sees SOL at 126 -> preserved day_ref_price=100 triggers 25% stop!
                m_stop = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"SOLUSDT": (125.95, 126.05)},
                    instruments={"SOLUSDT": snap.instruments["SOLUSDT"]},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=5),
                )
                self.assertEqual(m_stop["action"], "single_coin_stop")
                self.assertEqual(m_stop["triggered_symbols"], ["SOLUSDT"])

    def test_shadow_multi_day_and_intraday_stop_funding_settlement(self) -> None:
        # 1) Multi-day gap: holding 1 unit @ constant $100 across 2 skipped days at 1%/day -> deducts -$2.00!
        snap_d0 = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_d2 = _make_synthetic_snapshot(self.now + datetime.timedelta(days=2), n_syms=30)
        # Override BTCUSDT in snap_d2 to constant close=$100 and fr_bybit_daily=+1% on every day
        btc_d2 = snap_d2.series_by_symbol["BTCUSDT"]
        const_btc = DailySeries(
            symbol="BTCUSDT",
            day_ts_ms=btc_d2.day_ts_ms,
            high=tuple(101.0 for _ in btc_d2.day_ts_ms),
            close=tuple(100.0 for _ in btc_d2.day_ts_ms),
            oi_contracts=btc_d2.oi_contracts,
            fr_bybit_daily=tuple(0.01 for _ in btc_d2.day_ts_ms),
            fr_binance_daily=tuple(0.01 for _ in btc_d2.day_ts_ms),
        )
        snap_d2_custom = LiveMarketSnapshot(
            fetched_at_utc=snap_d2.fetched_at_utc,
            last_closed_day_ms=snap_d2.last_closed_day_ms,
            series_by_symbol={**snap_d2.series_by_symbol, "BTCUSDT": const_btc},
            live_bbo={**snap_d2.live_bbo, "BTCUSDT": (99.99, 100.01)},
            instruments=snap_d2.instruments,
            recent_funding_24h={**snap_d2.recent_funding_24h, "BTCUSDT": 0.01},
        )

        with tempfile.TemporaryDirectory() as td:
            # Seed state right after Day 0 rebalance holding exactly 1.0 BTC @ $100
            d0_end_ms = snap_d0.last_closed_day_ms + DAY_MS
            st0 = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F.value,
                equity_usd=5000.0,
                peak_equity_usd=5000.0,
                day_peak_equity_usd=5000.0,
                last_rebalance_day_utc="2026-12-16",
                last_funding_settled_ms=d0_end_ms,
                positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0)},
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st0.to_dict(), f)

            run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap_d2_custom,
                now_utc=self.now + datetime.timedelta(days=2),
            )
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_after = RuntimeState.from_dict(json.load(f))
            # 2 full unsettled days * 1.0 unit * $100 * 1% = -$2.00 exact!
            self.assertAlmostEqual(st_after.cumulative_funding_usd, -2.0, places=6)

        # 2) Intraday stop settles pre-close funding BEFORE closing position, and next rebalance
        #    settles only the non-double-counted remainder for remaining open positions!
        snap_d1 = _make_synthetic_snapshot(self.now + datetime.timedelta(days=1), n_syms=30)
        btc_d1 = snap_d1.series_by_symbol["BTCUSDT"]
        const_btc1 = DailySeries(
            symbol="BTCUSDT",
            day_ts_ms=btc_d1.day_ts_ms,
            high=tuple(101.0 for _ in btc_d1.day_ts_ms),
            close=tuple(100.0 for _ in btc_d1.day_ts_ms),
            oi_contracts=btc_d1.oi_contracts,
            fr_bybit_daily=tuple(0.01 for _ in btc_d1.day_ts_ms),
            fr_binance_daily=tuple(0.01 for _ in btc_d1.day_ts_ms),
        )
        snap_d1_custom = LiveMarketSnapshot(
            fetched_at_utc=snap_d1.fetched_at_utc,
            last_closed_day_ms=snap_d1.last_closed_day_ms,
            series_by_symbol={**snap_d1.series_by_symbol, "BTCUSDT": const_btc1},
            live_bbo={**snap_d1.live_bbo, "BTCUSDT": (99.99, 100.01)},
            instruments=snap_d1.instruments,
            recent_funding_24h={**snap_d1.recent_funding_24h, "BTCUSDT": 0.01},
        )
        with tempfile.TemporaryDirectory() as td2:
            d0_end_ms = snap_d0.last_closed_day_ms + DAY_MS
            st_i = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F.value,
                equity_usd=5000.0,
                peak_equity_usd=5000.0,
                day_peak_equity_usd=5000.0,
                last_rebalance_day_utc="2026-12-16",
                last_funding_settled_ms=d0_end_ms,
                positions={
                    "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0),
                    "SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", -1.0, 100.0, 100.0, 100.0),
                },
            )
            with open(os.path.join(td2, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_i.to_dict(), f)

            # Intraday at 16:30 UTC: 0.4% funding accrued on both coins, and SOL squeezes +26% -> stopped out!
            m_i = run_monitor_cycle(
                state_dir=td2,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                live_bbo={"BTCUSDT": (99.99, 100.01), "SOLUSDT": (125.99, 126.01)},
                now_utc=self.now + datetime.timedelta(hours=16),
                funding_rates_since_last={"BTCUSDT": 0.004, "SOLUSDT": 0.004},
            )
            self.assertEqual(m_i["action"], "single_coin_stop")
            with open(os.path.join(td2, "state.json"), "r", encoding="utf-8") as f:
                st_mid = RuntimeState.from_dict(json.load(f))
            # BTC long paid -$0.40, SOL short (marked @ $126 before close) received +$0.504 -> net +$0.104!
            self.assertAlmostEqual(st_mid.cumulative_funding_usd, -0.40 + 126.0 * 0.004, places=5)

            # Next day rebalance settles ONLY remaining 0.6% for still-open BTC (-$0.60), NOT double-counting 0.4%!
            run_rebalance_cycle(
                state_dir=td2,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap_d1_custom,
                now_utc=self.now + datetime.timedelta(days=1),
            )
            with open(os.path.join(td2, "state.json"), "r", encoding="utf-8") as f:
                st_end = RuntimeState.from_dict(json.load(f))
            # Total cumulative funding = BTC full day (-$1.00) + SOL pre-stop (+$0.504) = -$0.496 exact!
            self.assertAlmostEqual(st_end.cumulative_funding_usd, -1.00 + 126.0 * 0.004, places=5)

    def test_rebalance_reloads_state_under_lock_and_respects_concurrent_kill_switch(self) -> None:
        snap_d0 = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_d1 = _make_synthetic_snapshot(self.now + datetime.timedelta(days=1), n_syms=30)

        with tempfile.TemporaryDirectory() as td:
            run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap_d0,
                now_utc=self.now,
            )
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st0 = RuntimeState.from_dict(json.load(f))
            crash_bbo = {
                sym: (
                    pos.last_mark_price * (0.85 if pos.qty > 0.0 else 1.15) * 0.9999,
                    pos.last_mark_price * (0.85 if pos.qty > 0.0 else 1.15) * 1.0001,
                )
                for sym, pos in st0.positions.items()
            }

            # Interleave a monitor kill-switch RIGHT DURING rebalance's market-data fetch!
            def interleaved_fetch(**_: object) -> LiveMarketSnapshot:
                m_res = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    live_bbo=crash_bbo,
                    now_utc=self.now + datetime.timedelta(hours=23),
                )
                self.assertEqual(m_res["action"], "kill_switch_flatten")
                self.assertTrue(m_res["paused"])
                return snap_d1

            with mock.patch.object(runner_mod, "fetch_live_market_snapshot", side_effect=interleaved_fetch):
                with self.assertRaises(RiskRejectionError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.SHADOW,
                        profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                        initial_nav_usd=5000.0,
                        snapshot=None,
                        now_utc=self.now + datetime.timedelta(days=1),
                    )

            # Disk state MUST stay paused=True (never overwritten by stale pre-fetch rebalance state!).
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_final = RuntimeState.from_dict(json.load(f))
            self.assertTrue(st_final.paused)

    def test_live_small_rejects_hedge_mode_and_duplicate_positions(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-hedge-reject-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-hm", max_nav_usd=5000.0, max_order_usd=1000.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)

        def hedge_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [
                            {"symbol": "BTCUSDT", "side": "Buy", "size": "1.0", "positionIdx": 1, "markPrice": "100"},
                            {"symbol": "BTCUSDT", "side": "Sell", "size": "1.0", "positionIdx": 2, "markPrice": "100"},
                        ],
                        "nextPageCursor": "",
                    },
                }
            raise AssertionError(f"unexpected {path}")

        def dup_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [
                            {"symbol": "BTCUSDT", "side": "Buy", "size": "1.0", "positionIdx": 0, "markPrice": "100"},
                            {"symbol": "BTCUSDT", "side": "Sell", "size": "1.0", "positionIdx": 0, "markPrice": "100"},
                        ],
                        "nextPageCursor": "",
                    },
                }
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        canon_by_bb = {v: k for k, v in BYBIT_SYMBOL_MAP.items()}
        with mock.patch.dict(os.environ, env_vars):
            broker = BybitV5LiveSmallBroker(guard)
            with mock.patch.object(BybitV5LiveSmallBroker, "_signed_request", side_effect=hedge_signed):
                with self.assertRaises(RiskRejectionError):
                    broker.fetch_account_equity_and_positions(canon_by_bb)
            with mock.patch.object(BybitV5LiveSmallBroker, "_signed_request", side_effect=dup_signed):
                with self.assertRaises(RiskRejectionError):
                    broker.fetch_account_equity_and_positions(canon_by_bb)

    def test_live_small_partial_emergency_halve_persists_targets_without_double_halving(self) -> None:
        # Codex exact scenario: BTC=10, ETH=10 trigger -6% halve -> target BTC=5, ETH=5.
        # Pass 1 fills ONLY BTC (10 -> 5), ETH stays 10.
        # Pass 2 MUST submit reduce-only ONLY for ETH (10 -> 5) and NEVER halve BTC again (stays 5)!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-halve-target-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ht", max_nav_usd=5000.0, max_order_usd=1000.0)
        insts = {
            "BTCUSDT": InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.1", 0.1, 5.0, "0.01"),
            "ETHUSDT": InstrumentMeta("ETHUSDT", "ETHUSDT", "Trading", "0.1", 0.1, 5.0, "0.01"),
        }
        live_qty = {"BTCUSDT": 10.0, "ETHUSDT": 10.0}
        pass_num = [1]
        created_by_pass: dict[int, list[dict]] = {1: [], 2: []}

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ht"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3760.0"}]}}  # -6% DD from 4000
            if path == "/v5/position/list":
                lst = [
                    {"symbol": s, "side": "Buy", "size": f"{q:.4f}", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"}
                    for s, q in live_qty.items()
                    if q > 0.0
                ]
                return {"retCode": 0, "result": {"list": lst, "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    oid = body_or_query.split("orderId=")[1].split("&")[0]
                    q_filled = "5.0" if oid.startswith("fill-") else "0"
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled" if q_filled != "0" else "Cancelled", "cumExecQty": q_filled, "avgPrice": "94"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created_by_pass[pass_num[0]].append(body)
                sym = body["symbol"]
                # Pass 1: BTC fills 5.0 (10 -> 5), ETH IOC does not fill (stays 10)!
                # Pass 2: ETH fills 5.0 (10 -> 5)!
                if pass_num[0] == 1 and sym == "BTCUSDT":
                    live_qty["BTCUSDT"] = round(live_qty["BTCUSDT"] - float(body["qty"]), 6)
                    return {"retCode": 0, "result": {"orderId": "fill-btc-1"}}
                if pass_num[0] == 2 and sym == "ETHUSDT":
                    live_qty["ETHUSDT"] = round(live_qty["ETHUSDT"] - float(body["qty"]), 6)
                    return {"retCode": 0, "result": {"orderId": "fill-eth-2"}}
                return {"retCode": 0, "result": {"orderId": "unfilled-eth-1"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        bbo = {"BTCUSDT": (93.99, 94.01), "ETHUSDT": (93.99, 94.01)}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={
                        "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 10.0, 100.0, 100.0, 100.0),
                        "ETHUSDT": PositionState("ETHUSDT", "ETHUSDT", 10.0, 100.0, 100.0, 100.0),
                    },
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                # Pass 1: BTC halved 10 -> 5, ETH still 10 -> halved_today stays False, targets persisted!
                m1 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo=bbo,
                    instruments=insts,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(m1["action"], "emergency_halve")
                self.assertIn("ETHUSDT", m1["residual_positions"])
                self.assertNotIn("BTCUSDT", m1["residual_positions"])
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertFalse(st1.halved_today)
                self.assertAlmostEqual(st1.halve_target_abs_qty["BTCUSDT"], 5.0)
                self.assertAlmostEqual(st1.halve_target_abs_qty["ETHUSDT"], 5.0)

                # Pass 2: retry MUST ONLY order ETH (5.0 -> leaves 5.0), NEVER touch BTC (stays 5.0)!
                pass_num[0] = 2
                m2 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo=bbo,
                    instruments=insts,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=1),
                )
                self.assertEqual(m2["action"], "emergency_halve")
                self.assertEqual(m2["residual_positions"], {})
                self.assertEqual([b["symbol"] for b in created_by_pass[2]], ["ETHUSDT"])
                self.assertAlmostEqual(live_qty["BTCUSDT"], 5.0)
                self.assertAlmostEqual(live_qty["ETHUSDT"], 5.0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st2 = RuntimeState.from_dict(json.load(f))
                self.assertTrue(st2.halved_today)
                self.assertEqual(st2.halve_target_abs_qty, {})

    def test_live_small_rejects_unmanaged_non_canon_positions_and_monitor_fetches_all_exit_meta(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-non-canon-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-nc", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-nc"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "1.0", "avgPrice": "50"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3500.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [{"symbol": "ZECUSDT", "side": "Buy", "size": "1.0", "positionIdx": 0, "avgPrice": "50", "markPrice": "50"}],
                        "nextPageCursor": "",
                    },
                }
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "exit-zec-1"}}
            raise AssertionError(f"unexpected {path}")

        def fake_fetch_meta(symbols: object, bybit_map: object) -> tuple[dict, dict]:
            # Verify ZECUSDT was requested dynamically alongside Canon-40!
            self.assertIn("ZECUSDT", symbols)  # type: ignore[operator]
            self.assertEqual(bybit_map["ZECUSDT"], "ZECUSDT")  # type: ignore[index]
            return (
                {"ZECUSDT": InstrumentMeta("ZECUSDT", "ZECUSDT", "Trading", "0.01", 0.01, 5.0, "0.01")},
                {"ZECUSDT": (49.99, 50.01)},
            )

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                # 1) Rebalance rejects unmanaged non-Canon-40 position fail-closed!
                with self.assertRaises(RiskRejectionError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        initial_nav_usd=4000.0,
                        snapshot=snap,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )

                # 2) Monitor under latched pause dynamically fetches ZECUSDT metadata & flattens without KeyError!
                st_p = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    paused=True,
                    pause_reason="kill_switch",
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_p.to_dict(), f)
                with mock.patch.object(runner_mod, "fetch_bybit_instruments_and_bbo", side_effect=fake_fetch_meta):
                    m_res = run_monitor_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        live_bbo=None,
                        instruments=None,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                self.assertEqual(m_res["action"], "kill_switch_flatten")
                self.assertEqual(m_res["triggered_symbols"], ["ZECUSDT"])
                self.assertEqual(m_res["orders_submitted"], 1)

    def test_single_coin_hard_stop_executes_during_active_emergency_halve_retry(self) -> None:
        # Codex exact scenario: BTC=10 (halve target=5 still pending), SOL=-5 (already at halve target=5)
        # squeezes +26% -> MUST emit BOTH BTC halve (5.0) AND SOL full close stop (5.0)!
        guard = RiskGuard(ExecutionMode.SHADOW, StrategyProfile.MAIN_A_SIGNALNET_3F)
        st = RuntimeState(
            equity_usd=9800.0,
            peak_equity_usd=10000.0,
            day_peak_equity_usd=10000.0,
            halved_today=False,
            halve_target_abs_qty={"BTCUSDT": 5.0, "SOLUSDT": 5.0},
            positions={
                "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 10.0, 100.0, 100.0, 100.0),
                "SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", -5.0, 100.0, 100.0, 100.0),
            },
        )
        dec = guard.evaluate_intraday_risk(st, {"BTCUSDT": (99.99, 100.01), "SOLUSDT": (125.95, 126.05)})
        self.assertEqual(dec.action, "emergency_halve")
        by_sym = {o.symbol: o for o in dec.reduce_only_intents}
        self.assertIn("BTCUSDT", by_sym)
        self.assertIn("SOLUSDT", by_sym)
        self.assertAlmostEqual(by_sym["BTCUSDT"].delta_qty, 5.0)
        self.assertEqual(by_sym["BTCUSDT"].reason, "portfolio_emergency_halve_5pct")
        self.assertAlmostEqual(by_sym["SOLUSDT"].delta_qty, 5.0)
        self.assertEqual(by_sym["SOLUSDT"].side, "Buy")
        self.assertTrue(by_sym["SOLUSDT"].reason.startswith("single_coin_hard_stop_"))

    def test_live_small_cancelled_postonly_does_not_mark_rebalance_day_complete(self) -> None:
        # Codex exact scenario: all PostOnly rebalance orders auto-cancelled ("Cancelled", cumExecQty="0").
        # Must NOT advance last_rebalance_day_utc, so next run retries instead of skipping idempotently!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-cancelled-po-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-cp", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        order_status_reply = ["Cancelled"]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-cp"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    st_val = order_status_reply[0]
                    q_val = "0" if st_val != "Filled" else "1.0"
                    return {"retCode": 0, "result": {"list": [{"orderStatus": st_val, "cumExecQty": q_val, "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "po-cancel-1"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                r1 = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(r1["event"], "rebalance_incomplete_orders")
                self.assertEqual(r1["failed_orders_count"], r1["orders_submitted"])
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertIsNone(st1.last_rebalance_day_utc)

                # Retry when orders are accepted ("New") -> completes rebalance and sets last_rebalance_day_utc!
                order_status_reply[0] = "New"
                r2 = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=2),
                )
                self.assertEqual(r2["event"], "rebalance_executed")
                self.assertEqual(r2["failed_orders_count"], 0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st2 = RuntimeState.from_dict(json.load(f))
                self.assertEqual(st2.last_rebalance_day_utc, r2["signal_day_utc"])

    def test_shadow_cross_midnight_monitor_funding_does_not_undercharge_on_rebalance(self) -> None:
        # Codex exact scenario: constant price $100, holding 1.0 unit, 3%/day funding across 2 days ($6 total).
        # Cross-midnight monitor settles 4% ($4), then rebalance MUST settle remaining 2% ($2) -> $6 total (NOT $3!).
        snap_d0 = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_d2 = _make_synthetic_snapshot(self.now + datetime.timedelta(days=2), n_syms=30)
        btc_d2 = snap_d2.series_by_symbol["BTCUSDT"]
        const_btc = DailySeries(
            symbol="BTCUSDT",
            day_ts_ms=btc_d2.day_ts_ms,
            high=tuple(101.0 for _ in btc_d2.day_ts_ms),
            close=tuple(100.0 for _ in btc_d2.day_ts_ms),
            oi_contracts=btc_d2.oi_contracts,
            fr_bybit_daily=tuple(0.03 for _ in btc_d2.day_ts_ms),
            fr_binance_daily=tuple(0.03 for _ in btc_d2.day_ts_ms),
        )
        snap_d2_custom = LiveMarketSnapshot(
            fetched_at_utc=snap_d2.fetched_at_utc,
            last_closed_day_ms=snap_d2.last_closed_day_ms,
            series_by_symbol={**snap_d2.series_by_symbol, "BTCUSDT": const_btc},
            live_bbo={**snap_d2.live_bbo, "BTCUSDT": (99.99, 100.01)},
            instruments=snap_d2.instruments,
            recent_funding_24h={**snap_d2.recent_funding_24h, "BTCUSDT": 0.03},
        )
        with tempfile.TemporaryDirectory() as td:
            d0_end_ms = snap_d0.last_closed_day_ms + DAY_MS
            st0 = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F.value,
                equity_usd=5000.0,
                peak_equity_usd=5000.0,
                day_peak_equity_usd=5000.0,
                last_rebalance_day_utc="2026-12-16",
                funding_epoch_start_ms=d0_end_ms,
                last_funding_settled_ms=d0_end_ms,
                positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0)},
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st0.to_dict(), f)

            # Cross-midnight monitor runs on Day 2 (08:30Z) and settles 4% ($4) across Day 1 (3%) + Day 2 (1%).
            run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                live_bbo={"BTCUSDT": (99.99, 100.01)},
                now_utc=self.now + datetime.timedelta(days=1, hours=8, minutes=30),
                funding_rates_since_last={"BTCUSDT": 0.04},
            )
            # Day 3 rebalance closes out Day 1 + Day 2 (6% total) -> must charge remaining 2% ($2) -> -$6.00 total!
            run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap_d2_custom,
                now_utc=self.now + datetime.timedelta(days=2),
            )
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_end = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st_end.cumulative_funding_usd, -6.0, places=5)

    def test_latched_single_coin_stop_keeps_closing_residual_even_after_price_reverts(self) -> None:
        # Codex exact scenario: short ref=100, squeezed to 126 -> partial IOC reduces 10 -> 5.
        # Next monitor sees price revert to 124 (<25%) -> MUST STILL close remaining 5 until flat!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-latched-stop-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ls", max_nav_usd=5000.0, max_order_usd=2000.0)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "0.1", 0.1, 5.0, "0.01")
        live_qty = [10.0]
        pass_num = [1]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ls"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3900.0"}]}}
            if path == "/v5/position/list":
                lst = (
                    [{"symbol": "SOLUSDT", "side": "Sell", "size": f"{live_qty[0]:.4f}", "positionIdx": 0, "avgPrice": "100", "markPrice": "126"}]
                    if live_qty[0] > 0.0
                    else []
                )
                return {"retCode": 0, "result": {"list": lst, "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "5.0", "avgPrice": "125"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                if pass_num[0] == 1:
                    live_qty[0] = 5.0  # Partial fill: 10 -> 5!
                else:
                    live_qty[0] = 0.0  # Pass 2 closes remaining 5 -> 0!
                return {"retCode": 0, "result": {"orderId": f"stop-p{pass_num[0]}"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", -10.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                # Pass 1 @ 126: triggers stop, partially fills 10 -> 5, latches SOLUSDT in pending_coin_stops!
                m1 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"SOLUSDT": (125.95, 126.05)},
                    instruments={"SOLUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(m1["action"], "single_coin_stop")
                self.assertIn("SOLUSDT", m1["residual_positions"])
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertIn("SOLUSDT", st1.pending_coin_stops)

                # Pass 2 @ 124 (reverted below 25%!): MUST STILL close remaining 5 -> 0 and clear latch!
                pass_num[0] = 2
                m2 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"SOLUSDT": (123.95, 124.05)},
                    instruments={"SOLUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=1),
                )
                self.assertEqual(m2["action"], "single_coin_stop")
                self.assertEqual(m2["residual_positions"], {})
                self.assertAlmostEqual(live_qty[0], 0.0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st2 = RuntimeState.from_dict(json.load(f))
                self.assertEqual(st2.pending_coin_stops, [])

    def test_shadow_initial_open_midday_excludes_pre_open_funding_events(self) -> None:
        # Codex exact scenario: first Shadow rebalance opens at 12:00 UTC -> funding cursor MUST be 12:00 UTC
        # (not 00:00 UTC), so 13:00 UTC monitor excludes 08:00 UTC pre-open funding event!
        noon_utc = datetime.datetime(2026, 12, 17, 12, 0, tzinfo=datetime.timezone.utc)
        snap = _make_synthetic_snapshot(noon_utc, n_syms=30)
        with tempfile.TemporaryDirectory() as td:
            run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap,
                now_utc=noon_utc,
            )
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_open = RuntimeState.from_dict(json.load(f))
            noon_ms = int(noon_utc.timestamp() * 1000)
            self.assertEqual(st_open.last_funding_settled_ms, noon_ms)
            self.assertEqual(st_open.funding_epoch_start_ms, noon_ms)

            # Online monitor at 13:00 UTC queries funding with start_ms_exclusive == 12:00 UTC (never 00:00 UTC!)
            seen_starts: list[int] = []

            def fake_by_day(bbs: str, start_ms: int, end_ms: int) -> dict[int, float]:
                seen_starts.append(start_ms)
                return {}

            with mock.patch.object(
                runner_mod,
                "fetch_bybit_instruments_and_bbo",
                return_value=(snap.instruments, snap.live_bbo),
            ), mock.patch.object(runner_mod, "fetch_bybit_funding_by_day_between", side_effect=fake_by_day):
                run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    live_bbo=None,
                    now_utc=noon_utc + datetime.timedelta(hours=1),
                )
            self.assertGreater(len(seen_starts), 0)
            self.assertTrue(all(s == noon_ms for s in seen_starts))

    def test_shadow_midday_rebalance_settles_same_day_pre_rebalance_funding_before_changing_positions(self) -> None:
        # Codex exact scenario: opened Day 1 at 12:00 UTC (1.0 BTC @ $100), rebalanced Day 2 at 12:00 UTC.
        # Day 1 16:00 (1%) + Day 2 08:00 (1%) MUST BOTH settle (-$2.00 total) before rebalance changes holdings,
        # AND post-rebalance funding cursor advances to Day 2 12:00 UTC!
        d1_noon = datetime.datetime(2026, 12, 16, 12, 0, tzinfo=datetime.timezone.utc)
        d2_noon = datetime.datetime(2026, 12, 17, 12, 0, tzinfo=datetime.timezone.utc)
        d1_open_ms = int(datetime.datetime(2026, 12, 16, 0, 0, tzinfo=datetime.timezone.utc).timestamp() * 1000)
        d2_open_ms = int(datetime.datetime(2026, 12, 17, 0, 0, tzinfo=datetime.timezone.utc).timestamp() * 1000)
        d1_noon_ms = int(d1_noon.timestamp() * 1000)
        d2_noon_ms = int(d2_noon.timestamp() * 1000)

        snap_d2 = _make_synthetic_snapshot(d2_noon, n_syms=30)
        btc_d2 = snap_d2.series_by_symbol["BTCUSDT"]
        const_btc = DailySeries(
            symbol="BTCUSDT",
            day_ts_ms=btc_d2.day_ts_ms,
            high=tuple(101.0 for _ in btc_d2.day_ts_ms),
            close=tuple(100.0 for _ in btc_d2.day_ts_ms),
            oi_contracts=btc_d2.oi_contracts,
            fr_bybit_daily=btc_d2.fr_bybit_daily,
            fr_binance_daily=btc_d2.fr_binance_daily,
        )
        snap_d2_custom = LiveMarketSnapshot(
            fetched_at_utc=d2_noon,
            last_closed_day_ms=snap_d2.last_closed_day_ms,
            series_by_symbol={**snap_d2.series_by_symbol, "BTCUSDT": const_btc},
            live_bbo={**snap_d2.live_bbo, "BTCUSDT": (99.99, 100.01)},
            instruments=snap_d2.instruments,
            recent_funding_24h=snap_d2.recent_funding_24h,
        )

        def fake_by_day(bbs: str, start_ms: int, end_ms: int) -> dict[int, float]:
            self.assertEqual(start_ms, d1_noon_ms)
            self.assertEqual(end_ms, d2_noon_ms)
            # Day 1 16:00 (1%) + Day 2 08:00 (1%) = 2% across the 24h holding interval!
            return {d1_open_ms: 0.01, d2_open_ms: 0.01}

        with tempfile.TemporaryDirectory() as td:
            st1 = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F.value,
                equity_usd=5000.0,
                peak_equity_usd=5000.0,
                day_peak_equity_usd=5000.0,
                last_rebalance_day_utc="2026-12-15",
                funding_epoch_start_ms=d1_noon_ms,
                last_funding_settled_ms=d1_noon_ms,
                positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0)},
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st1.to_dict(), f)

            with mock.patch.object(
                runner_mod, "fetch_live_market_snapshot", return_value=snap_d2_custom
            ), mock.patch.object(
                runner_mod, "fetch_bybit_funding_by_day_between", side_effect=fake_by_day
            ):
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    initial_nav_usd=5000.0,
                    snapshot=None,
                    now_utc=d2_noon,
                )

            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st2 = RuntimeState.from_dict(json.load(f))
            # Both Day 1 16:00 (-$1) and Day 2 08:00 (-$1) booked before changing positions -> -$2.00 exact!
            self.assertAlmostEqual(st2.cumulative_funding_usd, -2.0, places=5)
            # Cursor advanced to Day 2 12:00 UTC so newly opened positions never inherit pre-12:00 funding!
            self.assertEqual(st2.last_funding_settled_ms, d2_noon_ms)
            self.assertEqual(st2.funding_epoch_start_ms, d2_noon_ms)

    def test_rebalance_blocked_while_pending_coin_stops_or_halve_incomplete(self) -> None:
        # Codex exact scenario: BTCUSDT has latched residual in pending_coin_stops during same-day retry.
        # Rebalance MUST fail closed instead of opening additional risk on BTCUSDT!
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        with tempfile.TemporaryDirectory() as td:
            st = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F.value,
                equity_usd=4000.0,
                peak_equity_usd=4000.0,
                day_peak_equity_usd=4000.0,
                pending_coin_stops=["BTCUSDT"],
                positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", -0.1, 100.0, 100.0, 126.0)},
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st.to_dict(), f)
            with self.assertRaises(RiskRejectionError):
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    now_utc=self.now,
                )

            # Also blocked when halve_target_abs_qty is still pending!
            st.pending_coin_stops = []
            st.halve_target_abs_qty = {"BTCUSDT": 0.05}
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st.to_dict(), f)
            with self.assertRaises(RiskRejectionError):
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    now_utc=self.now,
                )

    def test_live_small_kill_switch_and_paused_monitor_cancel_open_orders_even_when_flat(self) -> None:
        # Codex exact scenario: equity drops 4000 -> 3500 (-12.5%) while positions are EMPTY,
        # but a resting BTCUSDT PostOnly Buy order exists on Bybit -> MUST cancel & verify zero remaining!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-flat-cancel-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-fc", max_nav_usd=5000.0, max_order_usd=1000.0)
        inst = InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.001", 0.001, 5.0, "0.1")
        open_orders = [{"orderId": "resting-buy-1", "symbol": "BTCUSDT"}]
        cancel_calls = [0]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-fc"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3500.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/realtime":
                return {"retCode": 0, "result": {"list": list(open_orders), "nextPageCursor": ""}}
            if path == "/v5/order/cancel-all":
                cancel_calls[0] += 1
                open_orders.clear()
                return {"retCode": 0, "result": {"list": []}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                # 1) Initial flat kill-switch MUST cancel resting order and latch paused=True!
                m1 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"BTCUSDT": (49995.0, 50005.0)},
                    instruments={"BTCUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(m1["action"], "kill_switch_flatten")
                self.assertTrue(m1["paused"])
                self.assertEqual(m1["cancelled_open_orders"], 1)
                self.assertEqual(cancel_calls[0], 1)
                self.assertEqual(open_orders, [])

                # 2) Subsequent monitor while flat & paused MUST ALSO cancel any rogue open order!
                open_orders.append({"orderId": "rogue-order-2", "symbol": "BTCUSDT"})
                m2 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"BTCUSDT": (49995.0, 50005.0)},
                    instruments={"BTCUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=5),
                )
                self.assertTrue(m2["paused"])
                self.assertEqual(m2["cancelled_open_orders"], 1)
                self.assertEqual(cancel_calls[0], 2)
                self.assertEqual(open_orders, [])

    def test_small_position_unfilled_emergency_halve_does_not_falsely_mark_complete(self) -> None:
        # Codex exact scenario: qty=2, min_order_qty=1, qty_step="1", target_abs=1.
        # IOC does not fill -> live qty remains 2 (excess=1 == min_order_qty, still tradable!) -> MUST stay pending!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-small-halve-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-sh", max_nav_usd=5000.0, max_order_usd=1000.0)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "1", 1.0, 5.0, "0.01")
        live_qty = [2.0]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-sh"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3760.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [{"symbol": "SOLUSDT", "side": "Buy", "size": f"{live_qty[0]:.0f}", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"}],
                        "nextPageCursor": "",
                    },
                }
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "unfilled-small-1"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", 2.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                m1 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"SOLUSDT": (93.99, 94.01)},
                    instruments={"SOLUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(m1["action"], "emergency_halve")
                self.assertIn("SOLUSDT", m1["residual_positions"])
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertFalse(st1.halved_today)
                self.assertAlmostEqual(st1.halve_target_abs_qty["SOLUSDT"], 1.0)

    def test_ema_rebalances_dollar_neutral_legs_when_symbol_exits_universe(self) -> None:
        # Codex exact scenario: compute 30-symbol main_a_signalnet_3f, then drop a non-zero weighted symbol
        # (BTCUSDT) and pass prev_ema_weights_a -> 29-symbol target MUST stay strictly dollar-neutral (net=0)!
        snap30 = _make_synthetic_snapshot(self.now, n_syms=30)
        res30 = compute_target_weights(
            snap30.series_by_symbol, StrategyProfile.MAIN_A_SIGNALNET_3F, apply_deadband=False
        )
        self.assertGreater(abs(res30.ema_weights_a["BTCUSDT"]), 0.01)

        series29 = {s: ds for s, ds in snap30.series_by_symbol.items() if s != "BTCUSDT"}
        res29 = compute_target_weights(
            series29,
            StrategyProfile.MAIN_A_SIGNALNET_3F,
            prev_ema_weights_a=res30.ema_weights_a,
            apply_deadband=False,
        )
        long_sum = sum(w for w in res29.target_weights.values() if w > 0.0)
        short_sum = sum(-w for w in res29.target_weights.values() if w < 0.0)
        self.assertAlmostEqual(long_sum, short_sum, places=8)
        self.assertAlmostEqual(long_sum - short_sum, 0.0, places=8)
        self.assertLessEqual(max(abs(w) for w in res29.target_weights.values()), 0.10 + 1e-9)

    def test_live_small_monitor_latches_new_stop_discovered_after_order_cancel(self) -> None:
        # Codex exact scenario: BTC triggers 25% stop; during BTC cancel, a SOL short (-10) fills and is
        # also +26% adverse (126 vs day_ref=100). Re-eval MUST latch SOL in pending_coin_stops, cancel SOL
        # open orders, and on next monitor tick (even after SOL pulls back to 124 < 25%) flatten SOL's 5 residual!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-post-cancel-stop-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-pcs", max_nav_usd=5000.0, max_order_usd=2000.0)
        insts = {
            "BTCUSDT": InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.1", 0.1, 5.0, "0.01"),
            "SOLUSDT": InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "1", 1.0, 5.0, "0.01"),
        }
        # Start with only BTC short (-1.0) on exchange; SOL (-10.0) appears right when BTC open order is cancelled!
        live_pos = {"BTCUSDT": -1.0}
        open_orders = [
            {"orderId": "o-btc-1", "symbol": "BTCUSDT"},
            {"orderId": "o-sol-1", "symbol": "SOLUSDT"},
        ]
        cancelled_symbols: list[str] = []
        tick = [1]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-pcs"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3900.0"}]}}
            if path == "/v5/position/list":
                lst = [
                    {
                        "symbol": s,
                        "side": "Sell" if q < 0 else "Buy",
                        "size": f"{abs(q):.4f}",
                        "positionIdx": 0,
                        "avgPrice": "100",
                        "markPrice": "126" if tick[0] == 1 else "124",
                    }
                    for s, q in live_pos.items()
                    if abs(q) > 1e-12
                ]
                return {"retCode": 0, "result": {"list": lst, "nextPageCursor": ""}}
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    oid = body_or_query.split("orderId=")[1].split("&")[0]
                    if oid == "close-btc":
                        return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "1.0", "avgPrice": "126"}]}}
                    if oid == "close-sol-part":
                        return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "5", "avgPrice": "126"}]}}
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "5", "avgPrice": "124"}]}}
                if "symbol=" in body_or_query:
                    qsym = body_or_query.split("symbol=")[1].split("&")[0]
                    filtered = [o for o in open_orders if o["symbol"] == qsym]
                    return {"retCode": 0, "result": {"list": filtered, "nextPageCursor": ""}}
                return {"retCode": 0, "result": {"list": list(open_orders), "nextPageCursor": ""}}
            if path == "/v5/order/history":
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/cancel-all":
                body = json.loads(body_or_query)
                sym = body.get("symbol")
                cancelled_symbols.append(str(sym))
                if sym == "BTCUSDT":
                    open_orders[:] = [o for o in open_orders if o["symbol"] != "BTCUSDT"]
                    # Concurrent resting fill on SOL appears right after BTC cancel!
                    live_pos["SOLUSDT"] = -10.0
                elif sym == "SOLUSDT":
                    open_orders[:] = [o for o in open_orders if o["symbol"] != "SOLUSDT"]
                else:
                    open_orders.clear()
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                if body["symbol"] == "BTCUSDT":
                    live_pos["BTCUSDT"] = 0.0
                    return {"retCode": 0, "result": {"orderId": "close-btc"}}
                if body["symbol"] == "SOLUSDT":
                    if tick[0] == 1:
                        # Partial fill: -10 -> -5 remains!
                        live_pos["SOLUSDT"] = -5.0
                        return {"retCode": 0, "result": {"orderId": "close-sol-part"}}
                    live_pos["SOLUSDT"] = 0.0
                    return {"retCode": 0, "result": {"orderId": "close-sol-rest"}}
            raise AssertionError(f"unexpected {path} {body_or_query}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    daily_refs_day_utc="2026-12-16",
                    daily_ref_prices={"BTCUSDT": 100.0, "SOLUSDT": 100.0},
                    positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", -1.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                # Tick 1: BTC closes fully, SOL newly discovered after cancel partially fills (-10 -> -5)!
                m1 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"BTCUSDT": (125.99, 126.01), "SOLUSDT": (125.99, 126.01)},
                    instruments=insts,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(m1["action"], "single_coin_stop")
                self.assertIn("SOLUSDT", cancelled_symbols)
                self.assertEqual(m1["residual_positions"], {"SOLUSDT": 5.0})
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertEqual(st1.pending_coin_stops, ["SOLUSDT"])

                # Tick 2: SOL pulls back from 126 to 124 (<25%!) -> MUST still flatten latched 5.0 residual!
                tick[0] = 2
                m2 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"BTCUSDT": (123.99, 124.01), "SOLUSDT": (123.99, 124.01)},
                    instruments=insts,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=1),
                )
                self.assertEqual(m2["action"], "single_coin_stop")
                self.assertEqual(m2["residual_positions"], {})
                self.assertAlmostEqual(live_pos["SOLUSDT"], 0.0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st2 = RuntimeState.from_dict(json.load(f))
                self.assertEqual(st2.pending_coin_stops, [])

    def test_live_small_incomplete_first_rebalance_retry_preserves_equity_peak(self) -> None:
        # Codex exact scenario: first rebalance initialized peak=4000 on same day but stayed incomplete
        # (last_rebalance_day_utc=None). Retry sees live equity=3500 (-12.5%) -> peak & day_peak MUST stay 4000
        # so subsequent monitor triggers 10% kill-switch!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-first-init-peak-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-fi", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        live_equity = [4000.0]
        attempt = [1]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-fi"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": f"{live_equity[0]:.2f}"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    # Attempt 1: PostOnly auto-cancelled -> rebalance_incomplete_orders (last_rebalance_day_utc=None)!
                    status = "Cancelled" if attempt[0] == 1 else "New"
                    return {"retCode": 0, "result": {"list": [{"orderStatus": status, "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": f"ord-{attempt[0]}"}}
            if path == "/v5/order/cancel-all":
                return {"retCode": 0, "result": {"list": []}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                # Attempt 1: genuine first live init at $4,000 (initial_nav_usd=5000 placeholder -> anchored to 4000),
                # stays incomplete because orders cancelled!
                r1 = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=5000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(r1["event"], "rebalance_incomplete_orders")
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st1 = RuntimeState.from_dict(json.load(f))
                self.assertIsNone(st1.last_rebalance_day_utc)
                self.assertTrue(st1.live_initialized)
                self.assertAlmostEqual(st1.peak_equity_usd, 4000.0)
                self.assertAlmostEqual(st1.day_peak_equity_usd, 4000.0)

                # Attempt 2: equity drops to $3,500 (-12.5%) on same day; retry MUST NOT lower peaks to 3500!
                live_equity[0] = 3500.0
                attempt[0] = 2
                r2 = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=5000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=5),
                )
                self.assertEqual(r2["event"], "rebalance_executed")
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st2 = RuntimeState.from_dict(json.load(f))
                self.assertAlmostEqual(st2.peak_equity_usd, 4000.0)
                self.assertAlmostEqual(st2.day_peak_equity_usd, 4000.0)

                # Subsequent monitor sees $3,500 vs day_peak=$4,000 -> MUST fire 10% kill-switch!
                m = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo=snap.live_bbo,
                    instruments=snap.instruments,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=6),
                )
                self.assertEqual(m["action"], "kill_switch_flatten")
                self.assertTrue(m["paused"])

    def test_missing_bbo_preserves_shadow_residual_and_awaits_real_quote(self) -> None:
        # Codex exact scenario: paused Shadow account holding BTC=1.0 monitored with empty live_bbo={}
        # MUST NOT fabricate a 2bp fill; BTC stays 1.0 in state & residual_positions until real BBO arrives.
        # Also verify emergency_halve with partial missing BBO keeps halved_today=False and finishes cleanly later.
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        with tempfile.TemporaryDirectory() as td:
            st_paused = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=3500.0,
                peak_equity_usd=4000.0,
                day_peak_equity_usd=4000.0,
                paused=True,
                pause_reason="intraday_dd_12.50pct",
                positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 1.0, 100.0, 100.0, 100.0)},
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_paused.to_dict(), f)

            # 1) Empty BBO -> 0 fills, BTC remains 1.0, reported in missing_bbo_symbols & residual_positions!
            m_empty = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={},
                now_utc=self.now,
            )
            self.assertEqual(m_empty["action"], "kill_switch_flatten")
            self.assertEqual(m_empty["orders_submitted"], 0)
            self.assertEqual(m_empty["confirmed_fills_count"], 0)
            self.assertEqual(m_empty["missing_bbo_symbols"], ["BTCUSDT"])
            self.assertEqual(m_empty["residual_positions"], {"BTCUSDT": 1.0})
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_after_empty = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st_after_empty.positions["BTCUSDT"].qty, 1.0)

            # 2) Real BBO arrives -> BTC closes cleanly at real bid!
            m_real = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"BTCUSDT": (89.99, 90.01)},
                now_utc=self.now + datetime.timedelta(minutes=1),
            )
            self.assertEqual(m_real["action"], "kill_switch_flatten")
            self.assertEqual(m_real["confirmed_fills_count"], 1)
            self.assertEqual(m_real["missing_bbo_symbols"], [])
            self.assertEqual(m_real["residual_positions"], {})
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_flat = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st_flat.positions["BTCUSDT"].qty, 0.0)

        # 3) Emergency halve with missing BBO on ETH -> halves BTC only, keeps halved_today=False until ETH quote arrives!
        with tempfile.TemporaryDirectory() as td2:
            st_h = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=4000.0,
                peak_equity_usd=4000.0,
                day_peak_equity_usd=4000.0,
                positions={
                    "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 10.0, 100.0, 100.0, 100.0),
                    "ETHUSDT": PositionState("ETHUSDT", "ETHUSDT", 10.0, 100.0, 100.0, 100.0),
                },
            )
            with open(os.path.join(td2, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_h.to_dict(), f)

            # BTC drops $100 -> $76 (-$240 = -6% portfolio DD), ETH has NO BBO!
            mh1 = run_monitor_cycle(
                state_dir=td2,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"BTCUSDT": (75.99, 76.01)},
                now_utc=self.now,
            )
            self.assertEqual(mh1["action"], "emergency_halve")
            self.assertEqual(mh1["confirmed_fills_count"], 1)
            self.assertEqual(mh1["missing_bbo_symbols"], ["ETHUSDT"])
            self.assertEqual(mh1["residual_positions"], {"ETHUSDT": 10.0})
            with open(os.path.join(td2, "state.json"), "r", encoding="utf-8") as f:
                sth1 = RuntimeState.from_dict(json.load(f))
            self.assertFalse(sth1.halved_today)
            self.assertAlmostEqual(sth1.positions["BTCUSDT"].qty, 5.0)
            self.assertAlmostEqual(sth1.positions["ETHUSDT"].qty, 10.0)
            self.assertAlmostEqual(sth1.halve_target_abs_qty["ETHUSDT"], 5.0)

            # Next tick: real ETH BBO arrives -> halves ONLY ETH (10 -> 5), BTC stays 5, halved_today flips True!
            mh2 = run_monitor_cycle(
                state_dir=td2,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"BTCUSDT": (75.99, 76.01), "ETHUSDT": (99.99, 100.01)},
                now_utc=self.now + datetime.timedelta(minutes=1),
            )
            self.assertEqual(mh2["action"], "emergency_halve")
            self.assertEqual(mh2["confirmed_fills_count"], 1)
            self.assertEqual(mh2["missing_bbo_symbols"], [])
            self.assertEqual(mh2["residual_positions"], {})
            with open(os.path.join(td2, "state.json"), "r", encoding="utf-8") as f:
                sth2 = RuntimeState.from_dict(json.load(f))
            self.assertTrue(sth2.halved_today)
            self.assertEqual(sth2.halve_target_abs_qty, {})
            self.assertAlmostEqual(sth2.positions["BTCUSDT"].qty, 5.0)
            self.assertAlmostEqual(sth2.positions["ETHUSDT"].qty, 5.0)

    def test_live_small_emergency_halve_persists_targets_before_cancel_failure(self) -> None:
        # Codex exact scenario: equity drops 4000 -> 3760 (-6% DD), cancel_all_open_orders times out.
        # halve_target_abs_qty MUST already be persisted on disk BEFORE cancel fails, so when equity
        # bounces to 3840 (-4% < -5%) on next tick, monitor STILL completes the 50% halve!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-halve-precancel-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-hpc", max_nav_usd=5000.0, max_order_usd=2000.0)
        inst = InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.1", 0.1, 5.0, "0.01")
        live_qty = [10.0]
        live_eq = [3760.0]
        fail_cancel = [True]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-hpc"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": f"{live_eq[0]:.2f}"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [{"symbol": "BTCUSDT", "side": "Buy", "size": f"{live_qty[0]:.4f}", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"}],
                        "nextPageCursor": "",
                    },
                }
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "5.0", "avgPrice": "96"}]}}
                if fail_cancel[0]:
                    raise RuntimeError("simulated exchange cancel timeout")
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/history":
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                live_qty[0] = round(live_qty[0] - float(body["qty"]), 6)
                return {"retCode": 0, "result": {"orderId": "halve-btc-2"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 10.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)

                # Tick 1: cancel fails at -6% DD -> halve_target_abs_qty MUST already be on disk!
                with self.assertRaises(RuntimeError):
                    run_monitor_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        live_bbo={"BTCUSDT": (93.99, 94.01)},
                        instruments={"BTCUSDT": inst},
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_after_err = RuntimeState.from_dict(json.load(f))
                self.assertFalse(st_after_err.halved_today)
                self.assertAlmostEqual(st_after_err.halve_target_abs_qty["BTCUSDT"], 5.0)

                # Tick 2: equity recovers to $3,840 (-4% DD < -5%) -> MUST still execute latched halve!
                fail_cancel[0] = False
                live_eq[0] = 3840.0
                m2 = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={"BTCUSDT": (95.99, 96.01)},
                    instruments={"BTCUSDT": inst},
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(minutes=1),
                )
                self.assertEqual(m2["action"], "emergency_halve")
                self.assertEqual(m2["confirmed_fills_count"], 1)
                self.assertAlmostEqual(live_qty[0], 5.0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_done = RuntimeState.from_dict(json.load(f))
                self.assertTrue(st_done.halved_today)
                self.assertEqual(st_done.halve_target_abs_qty, {})

    def test_rebalance_rejects_missing_bbo_or_non_trading_instrument_without_marking_complete(self) -> None:
        # Codex exact scenario: 30 valid historical symbols with empty BBO (or partial missing BBO /
        # non-Trading instrument) MUST fail closed instead of returning rebalance_executed with 0 orders,
        # and once valid BBO returns on the same day, retry MUST execute normally!
        snap_ok = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_empty_bbo = LiveMarketSnapshot(
            fetched_at_utc=snap_ok.fetched_at_utc,
            last_closed_day_ms=snap_ok.last_closed_day_ms,
            series_by_symbol=snap_ok.series_by_symbol,
            live_bbo={},
            instruments=snap_ok.instruments,
            recent_funding_24h=snap_ok.recent_funding_24h,
        )
        # Pick one symbol guaranteed to have a non-zero target weight
        sig = compute_target_weights(snap_ok.series_by_symbol, StrategyProfile.MAIN_A_SIGNALNET_3F, apply_deadband=False)
        nonzero_sym = next(s for s, w in sig.target_weights.items() if abs(w) > 1e-6)
        snap_partial_bbo = LiveMarketSnapshot(
            fetched_at_utc=snap_ok.fetched_at_utc,
            last_closed_day_ms=snap_ok.last_closed_day_ms,
            series_by_symbol=snap_ok.series_by_symbol,
            live_bbo={k: v for k, v in snap_ok.live_bbo.items() if k != nonzero_sym},
            instruments=snap_ok.instruments,
            recent_funding_24h=snap_ok.recent_funding_24h,
        )
        closed_inst = InstrumentMeta(nonzero_sym, nonzero_sym, "Closed", "0.001", 0.001, 5.0, "0.01")
        snap_non_trading = LiveMarketSnapshot(
            fetched_at_utc=snap_ok.fetched_at_utc,
            last_closed_day_ms=snap_ok.last_closed_day_ms,
            series_by_symbol=snap_ok.series_by_symbol,
            live_bbo=snap_ok.live_bbo,
            instruments={**snap_ok.instruments, nonzero_sym: closed_inst},
            recent_funding_24h=snap_ok.recent_funding_24h,
        )

        with tempfile.TemporaryDirectory() as td:
            for bad_snap in (snap_empty_bbo, snap_partial_bbo, snap_non_trading):
                with self.assertRaises(RiskRejectionError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.SHADOW,
                        profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                        initial_nav_usd=5000.0,
                        snapshot=bad_snap,
                        now_utc=self.now,
                    )

            # Once real quotes recover on the same day, rebalance executes full portfolio cleanly!
            r_ok = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                initial_nav_usd=5000.0,
                snapshot=snap_ok,
                now_utc=self.now + datetime.timedelta(minutes=5),
            )
            self.assertEqual(r_ok["event"], "rebalance_executed")
            self.assertGreater(r_ok["confirmed_fills_count"], 0)

    def test_live_small_persists_accepted_order_ids_and_readbacks_before_mid_batch_failure(self) -> None:
        # Codex exact scenario:
        # 1) In rebalance: /v5/order/create succeeds with orderId, then immediate fill readback times out ->
        #    ledger.jsonl MUST already contain live_order_accepted (with orderId) + live_order_readback_error!
        # 2) In monitor: Order 1 succeeds + reads back fill, then Order 2 /v5/order/create times out ->
        #    ledger.jsonl MUST contain Order 1 live_order_accepted + live_order_readback (confirmed_qty=5.0)
        #    AND live_order_submit_error for Order 2!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-per-order-audit-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-poa", max_nav_usd=5000.0, max_order_usd=2000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)

        def rebalance_readback_timeout(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-poa"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    raise RuntimeError("simulated fill readback timeout")
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "ord-reb-accepted-1"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=rebalance_readback_timeout
        ):
            with tempfile.TemporaryDirectory() as td:
                with self.assertRaises(RuntimeError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        initial_nav_usd=4000.0,
                        snapshot=snap,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                with open(os.path.join(td, "ledger.jsonl"), "r", encoding="utf-8") as f:
                    events = [json.loads(line) for line in f if line.strip()]
                accepted = [e for e in events if e["event"] == "live_order_accepted"]
                rb_err = [e for e in events if e["event"] == "live_order_readback_error"]
                self.assertEqual(len(accepted), 1)
                self.assertEqual(accepted[0]["order_id"], "ord-reb-accepted-1")
                self.assertEqual(len(rb_err), 1)
                self.assertEqual(rb_err[0]["order_id"], "ord-reb-accepted-1")

        # 2) Monitor batch: BTC order succeeds + fills 5.0, then ETH order creation times out!
        insts = {
            "BTCUSDT": InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.1", 0.1, 5.0, "0.01"),
            "ETHUSDT": InstrumentMeta("ETHUSDT", "ETHUSDT", "Trading", "0.1", 0.1, 5.0, "0.01"),
        }
        create_cnt = [0]

        def monitor_second_order_timeout(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-poa"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3760.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [
                            {"symbol": "BTCUSDT", "side": "Buy", "size": "10.0", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"},
                            {"symbol": "ETHUSDT", "side": "Buy", "size": "10.0", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"},
                        ],
                        "nextPageCursor": "",
                    },
                }
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "5.0", "avgPrice": "94"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/history":
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/create":
                create_cnt[0] += 1
                if create_cnt[0] == 1:
                    return {"retCode": 0, "result": {"orderId": "ord-mon-btc-1"}}
                raise RuntimeError("simulated second order create timeout")
            raise AssertionError(f"unexpected {path}")

        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=monitor_second_order_timeout
        ):
            with tempfile.TemporaryDirectory() as td2:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={
                        "BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 10.0, 100.0, 100.0, 100.0),
                        "ETHUSDT": PositionState("ETHUSDT", "ETHUSDT", 10.0, 100.0, 100.0, 100.0),
                    },
                )
                with open(os.path.join(td2, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)
                with self.assertRaises(RuntimeError):
                    run_monitor_cycle(
                        state_dir=td2,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        live_bbo={"BTCUSDT": (93.99, 94.01), "ETHUSDT": (93.99, 94.01)},
                        instruments=insts,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                with open(os.path.join(td2, "ledger.jsonl"), "r", encoding="utf-8") as f:
                    events2 = [json.loads(line) for line in f if line.strip()]
                acc2 = [e for e in events2 if e["event"] == "live_order_accepted"]
                rb2 = [e for e in events2 if e["event"] == "live_order_readback"]
                err2 = [e for e in events2 if e["event"] == "live_order_submit_error"]
                self.assertEqual(len(acc2), 1)
                self.assertEqual(acc2[0]["order_id"], "ord-mon-btc-1")
                self.assertEqual(len(rb2), 1)
                self.assertEqual(rb2[0]["order_id"], "ord-mon-btc-1")
                self.assertAlmostEqual(rb2[0]["confirmed_qty"], 5.0)
                self.assertEqual(len(err2), 1)
                self.assertEqual(err2[0]["prior_accepted_order_ids"], ["ord-mon-btc-1"])

    def test_live_small_records_actual_fill_fee_and_marks_unknown_fee_none(self) -> None:
        # Codex exact scenario:
        # 1) Confirmed fill with cumExecQty=1, avgPrice=100, cumExecFee=0.055 -> receipt.fee_usd == 0.055
        #    and rebalance fees_usd_cycle aggregates actual fees (never hardcoded 0.0)!
        # 2) Confirmed fill omitting cumExecFee -> receipt.fee_usd is None and fees_usd_cycle is None (unknown)!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-live-fee-audit-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-fee", max_nav_usd=5000.0, max_order_usd=2000.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.1", 0.1, 5.0, "0.01")
        intent = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 1.0, 100.0, 100.0, 99.99, 100.01, False, "daily_rebalance")
        fee_payload: list[dict] = [{"orderStatus": "Filled", "cumExecQty": "1", "avgPrice": "100", "cumExecFee": "0.055"}]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-fee"}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "ord-fee-1"}}
            if path == "/v5/order/realtime":
                return {"retCode": 0, "result": {"list": list(fee_payload)}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3760.0"}]}}
            if path == "/v5/position/list":
                return {
                    "retCode": 0,
                    "result": {
                        "list": [{"symbol": "BTCUSDT", "side": "Buy", "size": "2.0", "positionIdx": 0, "avgPrice": "100", "markPrice": "94"}],
                        "nextPageCursor": "",
                    },
                }
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            broker = BybitV5LiveSmallBroker(guard)
            with tempfile.TemporaryDirectory() as td:
                ledger = os.path.join(td, "ledger.jsonl")
                # 1) Known cumExecFee = 0.055
                r_known = broker.submit_orders([intent], {"BTCUSDT": inst}, self.now, 4000.0, audit_ledger_path=ledger)
                self.assertEqual(len(r_known), 1)
                self.assertAlmostEqual(r_known[0].notional_usd, 100.0)
                self.assertAlmostEqual(r_known[0].fee_usd or 0.0, 0.055, places=6)

                # 2) Omitted cumExecFee on confirmed fill -> fee_usd MUST be None (never 0.0)!
                fee_payload[:] = [{"orderStatus": "Filled", "cumExecQty": "1", "avgPrice": "100"}]
                r_unknown = broker.submit_orders([intent], {"BTCUSDT": inst}, self.now, 4000.0, audit_ledger_path=ledger)
                self.assertEqual(len(r_unknown), 1)
                self.assertIsNone(r_unknown[0].fee_usd)

                with open(ledger, "r", encoding="utf-8") as f:
                    rbs = [json.loads(ln) for ln in f if json.loads(ln)["event"] == "live_order_readback"]
                self.assertAlmostEqual(rbs[0]["fee_usd"], 0.055, places=6)
                self.assertIsNone(rbs[1]["fee_usd"])

            # 3) End-to-end monitor receipt aggregates known fee (0.055) vs unknown (None)!
            with tempfile.TemporaryDirectory() as td2:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=4000.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 2.0, 100.0, 100.0, 100.0)},
                )
                with open(os.path.join(td2, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)
                fee_payload[:] = [{"orderStatus": "Filled", "cumExecQty": "1", "avgPrice": "94", "cumExecFee": "0.0517"}]

                def mon_signed(method: str, path: str, body_or_query: str) -> dict:
                    if path == "/v5/order/realtime" and "orderId=" not in body_or_query:
                        return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
                    return fake_signed(method, path, body_or_query)

                with mock.patch.object(BybitV5LiveSmallBroker, "_signed_request", side_effect=mon_signed):
                    m = run_monitor_cycle(
                        state_dir=td2,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        live_bbo={"BTCUSDT": (93.99, 94.01)},
                        instruments={"BTCUSDT": inst},
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                self.assertAlmostEqual(m["fees_usd_cycle"], 0.0517, places=4)

    def test_same_day_rebalance_rejected_after_completed_emergency_halve_or_coin_stop(self) -> None:
        # Codex exact scenario: LiveSmall emergency halve already completed on same day (halved_today=True,
        # halve_target_abs_qty={}, last_rebalance_day_utc=None, equity=3760, day_peak=4000).
        # Same-day rebalance retry MUST fail closed (0 orders submitted!) so full risk is never restored;
        # next UTC trading day rebalance MUST succeed and reset halved_today=False!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-same-day-halve-guard-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-sdh", max_nav_usd=5000.0, max_order_usd=2000.0)
        snap_today = _make_synthetic_snapshot(self.now, n_syms=30)
        snap_next = _make_synthetic_snapshot(self.now + datetime.timedelta(days=1), n_syms=30)
        today_str = datetime.datetime.fromtimestamp(
            snap_today.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
        ).strftime("%Y-%m-%d")
        orders_created: list[dict] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-sdh"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3760.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                orders_created.append(json.loads(body_or_query))
                return {"retCode": 0, "result": {"orderId": f"ord-next-{len(orders_created)}"}}
            raise AssertionError(f"unexpected {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st_halved = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=3760.0,
                    peak_equity_usd=4000.0,
                    day_peak_equity_usd=4000.0,
                    last_rebalance_day_utc=None,
                    live_initialized=True,
                    halved_today=True,
                    daily_refs_day_utc=today_str,
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_halved.to_dict(), f)

                # 1) Same-day retry after completed emergency halve -> REJECTED fail-closed, 0 orders!
                with self.assertRaises(RiskRejectionError):
                    run_rebalance_cycle(
                        state_dir=td,
                        mode=ExecutionMode.LIVE_SMALL,
                        profile=prof,
                        initial_nav_usd=4000.0,
                        snapshot=snap_today,
                        envelope=env,
                        confirm_live_small=True,
                        now_utc=self.now,
                    )
                self.assertEqual(len(orders_created), 0)

                # 2) Next UTC day rebalance -> allowed and resets halved_today=False!
                rec_next = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap_next,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now + datetime.timedelta(days=1),
                )
                self.assertEqual(rec_next["event"], "rebalance_executed")
                self.assertGreater(len(orders_created), 0)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_next = RuntimeState.from_dict(json.load(f))
                self.assertFalse(st_next.halved_today)

        # 3) Same-day single-coin stop protection: stopped_symbols_today blocks same-day re-entry!
        guard = RiskGuard(ExecutionMode.SHADOW, prof)
        st_stop = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=prof.value,
            equity_usd=4000.0,
            daily_refs_day_utc=today_str,
            stopped_symbols_today=["BTCUSDT"],
        )
        reopen_intent = OrderIntent("BTCUSDT", "BTCUSDT", "Buy", 0.01, 500.0, 50000.0, 49995.0, 50005.0, False, "daily_rebalance")
        with self.assertRaises(RiskRejectionError):
            guard.validate_rebalance_batch(
                state=st_stop,
                target_weights={"BTCUSDT": 0.08},
                intents=[reopen_intent],
                data_age_sec=5.0,
                valid_symbol_count=30,
                now_utc=self.now,
                signal_day_utc=today_str,
            )

    def test_envelope_sign_verify_and_bounds_fail_closed(self) -> None:
        hmac_key = hashlib.sha256(b"monday-xs-offline-signer-fixture").hexdigest()
        with tempfile.TemporaryDirectory() as td:
            key_path = os.path.join(td, "hmac.key")
            with open(key_path, "w", encoding="utf-8") as f:
                f.write(hmac_key + "\n")
            os.chmod(key_path, 0o600)
            env_path = os.path.join(td, "livesmall_envelope.json")

            # 1) Valid offline sign + write + verify
            signed = envelope_mod.sign_live_small_envelope(
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                account_id="uid-sub-1",
                max_nav_usd=2500.0,
                max_order_usd=250.0,
                ttl_days=14.0,
                hmac_key_file=key_path,
                now_utc=self.now,
            )
            envelope_mod.write_envelope_atomic(env_path, signed)
            self.assertEqual(os.stat(env_path).st_mode & 0o777, 0o600)

            ver = envelope_mod.verify_envelope_file(
                envelope_path=env_path,
                nav_usd=2000.0,
                expected_account_id="uid-sub-1",
                hmac_key_file=key_path,
                now_utc=self.now,
            )
            self.assertEqual(ver["event"], "envelope_verified")
            self.assertEqual(ver["account_id"], "uid-sub-1")
            self.assertEqual(ver["spec_sha256"], spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F))

            # 2) Tampered envelope fails closed
            with open(env_path, "r", encoding="utf-8") as f:
                tampered = json.load(f)
            tampered["max_nav_usd"] = 9999.0
            tampered_path = os.path.join(td, "tampered.json")
            with open(tampered_path, "w", encoding="utf-8") as f:
                json.dump(tampered, f)
            with self.assertRaises(RiskRejectionError):
                envelope_mod.verify_envelope_file(
                    envelope_path=tampered_path,
                    hmac_key_file=key_path,
                    now_utc=self.now,
                )

            # 3) Open-permission key file (0644) and symlink key file fail closed
            os.chmod(key_path, 0o644)
            with self.assertRaises(RiskRejectionError):
                envelope_mod.load_hmac_key(key_path)
            os.chmod(key_path, 0o600)
            link_path = os.path.join(td, "hmac.link")
            os.symlink(key_path, link_path)
            with self.assertRaises(RiskRejectionError):
                envelope_mod.load_hmac_key(link_path)

            # 4) Out-of-bounds caps fail closed at sign time
            bad_kwargs_list = [
                {"max_nav_usd": 1000.0, "max_order_usd": 100.0},  # < $2000 clean floor
                {"max_nav_usd": 50000.0, "max_order_usd": 500.0},  # > $25000 LiveSmall cap
                {"max_nav_usd": 2500.0, "max_order_usd": 350.0},  # > max_nav * max_single_coin_weight (12%)
                {"max_nav_usd": 2500.0, "max_order_usd": 250.0, "ttl_days": 45.0},  # > 30d TTL
                {"max_nav_usd": 2500.0, "max_order_usd": 250.0, "max_slippage_bps": 40.0},  # > 25bp
                {"max_nav_usd": 2500.0, "max_order_usd": 250.0, "account_id": " uid-space "},
            ]
            for bad in bad_kwargs_list:
                params = {
                    "profile": StrategyProfile.MAIN_B_ALLWEATHER_4F,
                    "account_id": "uid-sub-1",
                    "hmac_key_file": key_path,
                    "now_utc": self.now,
                    **bad,
                }
                with self.assertRaises(RiskRejectionError):
                    envelope_mod.sign_live_small_envelope(**params)  # type: ignore[arg-type]

            # 5) CLI exit codes: 0 on valid sign+verify, 2 on rejected verify
            cli_out = os.path.join(td, "cli_env.json")
            self.assertEqual(
                envelope_mod.main([
                    "sign",
                    "--profile", "main_b_allweather_4f",
                    "--account-id", "uid-sub-1",
                    "--max-nav-usd", "2500",
                    "--max-order-usd", "250",
                    "--ttl-days", "14",
                    "--hmac-key-file", key_path,
                    "--output", cli_out,
                ]),
                0,
            )
            self.assertEqual(
                envelope_mod.main([
                    "verify",
                    "--envelope", cli_out,
                    "--nav-usd", "2000",
                    "--expected-account-id", "uid-sub-1",
                    "--hmac-key-file", key_path,
                ]),
                0,
            )
            self.assertEqual(
                envelope_mod.main([
                    "verify",
                    "--envelope", cli_out,
                    "--nav-usd", "2000",
                    "--expected-account-id", "uid-wrong",
                    "--hmac-key-file", key_path,
                ]),
                2,
            )

    def test_envelope_preflight_account_enforces_one_way_clean_flat_equity_and_state(self) -> None:
        hmac_key = hashlib.sha256(b"monday-xs-preflight-acct-fixture").hexdigest()
        prof = StrategyProfile.MAIN_B_ALLWEATHER_4F
        env = envelope_mod.sign_live_small_envelope(
            profile=prof,
            account_id="uid-clean-1",
            max_nav_usd=2500.0,
            max_order_usd=250.0,
            ttl_days=14.0,
            hmac_secret=hmac_key,
            now_utc=self.now,
        )

        mock_acct = {
            "uid": "uid-clean-1",
            "equity": "2200.0",
            "btc_probe": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}],
            "positions": [],
            "open_orders": [],
        }

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": mock_acct["uid"]}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": mock_acct["equity"]}]}}
            if path == "/v5/position/list":
                if "symbol=BTCUSDT" in body_or_query:
                    return {"retCode": 0, "result": {"list": list(mock_acct["btc_probe"])}}
                return {"retCode": 0, "result": {"list": list(mock_acct["positions"]), "nextPageCursor": ""}}
            if path == "/v5/order/realtime":
                return {"retCode": 0, "result": {"list": list(mock_acct["open_orders"]), "nextPageCursor": ""}}
            raise AssertionError(f"unexpected mutating or unknown path in read-only preflight: {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            env_path = os.path.join(td, "env.json")
            envelope_mod.write_envelope_atomic(env_path, env)

            # 1) Clean One-Way Mode sub-account passes read-only preflight with 0 orders
            ok = envelope_mod.preflight_live_small_account(
                envelope_path=env_path,
                state_dir=td,
                expected_profile=prof,
                now_utc=self.now,
            )
            self.assertEqual(ok["event"], "live_small_preflight_ok")
            self.assertEqual(ok["account_id"], "uid-clean-1")
            self.assertAlmostEqual(ok["live_equity_usd"], 2200.0)
            self.assertTrue(ok["one_way_mode_verified"])
            self.assertEqual(ok["live_orders_submitted"], 0)

            # 1b) Profile mismatch against service's expected profile MUST fail closed!
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(
                    envelope_path=env_path,
                    state_dir=td,
                    expected_profile=StrategyProfile.MAIN_A_SIGNALNET_3F,
                    now_utc=self.now,
                )

            # 2) Hedge Mode on flat BTCUSDT probe MUST fail closed!
            mock_acct["btc_probe"] = [
                {"symbol": "BTCUSDT", "positionIdx": 1, "size": "0"},
                {"symbol": "BTCUSDT", "positionIdx": 2, "size": "0"},
            ]
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(envelope_path=env_path, now_utc=self.now)
            mock_acct["btc_probe"] = [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]

            # 3) Equity below $2000 floor or above max_nav_usd fails closed!
            mock_acct["equity"] = "1500.0"
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(envelope_path=env_path, now_utc=self.now)
            mock_acct["equity"] = "3000.0"
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(envelope_path=env_path, now_utc=self.now)
            mock_acct["equity"] = "2200.0"

            # 4) Existing open position rejected by default; allowed only with allow_existing_positions=True
            mock_acct["positions"] = [
                {"symbol": "BTCUSDT", "side": "Buy", "size": "0.01", "positionIdx": 0, "avgPrice": "90000", "markPrice": "90000"}
            ]
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(envelope_path=env_path, now_utc=self.now)
            ok_resume = envelope_mod.preflight_live_small_account(
                envelope_path=env_path, allow_existing_positions=True, now_utc=self.now
            )
            self.assertEqual(ok_resume["open_positions_count"], 1)
            mock_acct["positions"] = []

            # 5) Resting open order rejected by default
            mock_acct["open_orders"] = [{"orderId": "resting-1", "symbol": "BTCUSDT"}]
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(envelope_path=env_path, now_utc=self.now)
            mock_acct["open_orders"] = []

            # 6) Paused state.json in state_dir fails closed!
            st_paused = RuntimeState(
                mode=ExecutionMode.LIVE_SMALL.value,
                profile=prof.value,
                paused=True,
                pause_reason="manual_stop",
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_paused.to_dict(), f)
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(
                    envelope_path=env_path, state_dir=td, now_utc=self.now
                )

    def test_main_b_micro_10c_selection_excludes_btc_eth_hysteresis_and_deadband(self) -> None:
        from python.xs_multi_alpha.spec import (
            MICRO_10C_EXCLUDED_SYMBOLS,
            MICRO_10C_TARGET_GROSS,
            build_frozen_spec,
        )

        # Frozen 40-coin spec_sha256 MUST stay unchanged while micro_10c has its own distinct hash.
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F),
            "b315d6afa424cba641a71b78831e012adefbcfa5357935b3247adff0e4c554f6",
        )
        self.assertNotEqual(
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C),
            spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F),
        )
        self.assertIn("micro_10c", build_frozen_spec(StrategyProfile.MAIN_B_MICRO_10C))

        snap_raw = _make_synthetic_snapshot(self.now, n_syms=40)
        # Match real Bybit micro-eligible lot granularity (stepUSD <= $5.57 for all non-BTC/ETH/BNB/LTC coins).
        micro_insts = {
            s: InstrumentMeta(
                symbol=im.symbol,
                bybit_symbol=im.bybit_symbol,
                status=im.status,
                qty_step="0.001",
                min_order_qty=0.001,
                min_notional_usd=5.0,
                tick_size=im.tick_size,
            )
            for s, im in snap_raw.instruments.items()
        }
        snap = LiveMarketSnapshot(
            fetched_at_utc=snap_raw.fetched_at_utc,
            last_closed_day_ms=snap_raw.last_closed_day_ms,
            series_by_symbol=snap_raw.series_by_symbol,
            live_bbo=snap_raw.live_bbo,
            instruments=micro_insts,
            recent_funding_24h=snap_raw.recent_funding_24h,
        )
        res = compute_target_weights(
            snap.series_by_symbol,
            profile=StrategyProfile.MAIN_B_MICRO_10C,
        )
        tw = res.target_weights
        for ex in MICRO_10C_EXCLUDED_SYMBOLS:
            self.assertEqual(tw.get(ex, 0.0), 0.0)
        longs = [s for s, w in tw.items() if w > 1e-9]
        shorts = [s for s, w in tw.items() if w < -1e-9]
        self.assertEqual(len(longs), 5)
        self.assertEqual(len(shorts), 5)
        self.assertAlmostEqual(sum(abs(w) for w in tw.values()), MICRO_10C_TARGET_GROSS, places=6)
        self.assertAlmostEqual(sum(tw.values()), 0.0, places=6)

        # Rank hysteresis: derive full 4F ranking on the same snapshot so we pick exact rank #6 & #10 longs.
        res_4f = compute_target_weights(
            snap.series_by_symbol,
            profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
        )
        ranked_pos = sorted(
            ((s, w) for s, w in res_4f.target_weights.items() if s not in MICRO_10C_EXCLUDED_SYMBOLS and w > 1e-9),
            key=lambda x: (-x[1], x[0]),
        )
        ranked_neg = sorted(
            ((s, w) for s, w in res_4f.target_weights.items() if s not in MICRO_10C_EXCLUDED_SYMBOLS and w < -1e-9),
            key=lambda x: (x[1], x[0]),
        )
        rank6_long = ranked_pos[5][0]  # inside top 5 + hysteresis(2) = top 7 -> MUST be retained
        rank9_long = ranked_pos[8][0]  # outside top 7 -> MUST exit to 0.0 (even with small prev_w < deadband!)
        rank1_long = ranked_pos[0][0]
        prev_live = {
            rank1_long: 0.098,  # within deadband 0.015 of 0.094 -> stays 0.098
            rank6_long: 0.094,  # hysteresis retains rank #6
            rank9_long: 0.010,  # small leftover outside top 7 -> MUST exit to 0.0, NOT suppressed by deadband!
            ranked_neg[0][0]: -0.094,
        }
        res_h = compute_target_weights(
            snap.series_by_symbol,
            profile=StrategyProfile.MAIN_B_MICRO_10C,
            prev_live_weights=prev_live,
            apply_deadband=True,
        )
        self.assertGreater(res_h.target_weights[rank6_long], 0.0)
        self.assertEqual(res_h.target_weights[rank9_long], 0.0)
        self.assertAlmostEqual(res_h.target_weights[rank1_long], 0.098, places=6)

    def test_main_b_micro_10c_envelope_preflight_live_rebalance_and_kill_switch(self) -> None:
        hmac_key = hashlib.sha256(b"monday-xs-micro10c-live-fixture").hexdigest()
        prof = StrategyProfile.MAIN_B_MICRO_10C

        # Bounds: accepts $70..$2000 for micro_10c; rejects $50 and $2500; 40-coin still rejects $150.
        with self.assertRaises(RiskRejectionError):
            envelope_mod.sign_live_small_envelope(
                profile=prof, account_id="uid-m10", max_nav_usd=50.0, max_order_usd=6.0, hmac_secret=hmac_key, now_utc=self.now
            )
        with self.assertRaises(RiskRejectionError):
            envelope_mod.sign_live_small_envelope(
                profile=prof, account_id="uid-m10", max_nav_usd=2500.0, max_order_usd=100.0, hmac_secret=hmac_key, now_utc=self.now
            )
        with self.assertRaises(RiskRejectionError):
            envelope_mod.sign_live_small_envelope(
                profile=StrategyProfile.MAIN_B_ALLWEATHER_4F,
                account_id="uid-m10",
                max_nav_usd=150.0,
                max_order_usd=18.0,
                hmac_secret=hmac_key,
                now_utc=self.now,
            )

        env = envelope_mod.sign_live_small_envelope(
            profile=prof,
            account_id="uid-m10",
            max_nav_usd=150.0,
            max_order_usd=18.0,
            ttl_days=14.0,
            hmac_secret=hmac_key,
            now_utc=self.now,
        )

        snap_raw = _make_synthetic_snapshot(self.now, n_syms=40)
        # Match real Bybit micro-eligible lot granularity (stepUSD <= $5.57 for all non-BTC/ETH/BNB/LTC coins).
        micro_insts = {
            s: InstrumentMeta(
                symbol=im.symbol,
                bybit_symbol=im.bybit_symbol,
                status=im.status,
                qty_step="0.001",
                min_order_qty=0.001,
                min_notional_usd=5.0,
                tick_size=im.tick_size,
            )
            for s, im in snap_raw.instruments.items()
        }
        snap = LiveMarketSnapshot(
            fetched_at_utc=snap_raw.fetched_at_utc,
            last_closed_day_ms=snap_raw.last_closed_day_ms,
            series_by_symbol=snap_raw.series_by_symbol,
            live_bbo=snap_raw.live_bbo,
            instruments=micro_insts,
            recent_funding_24h=snap_raw.recent_funding_24h,
        )
        created_orders: list[dict] = []
        mock_state = {"equity": "87.04", "positions": []}

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-m10"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": mock_state["equity"]}]}}
            if path == "/v5/position/list":
                if "symbol=BTCUSDT" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                return {"retCode": 0, "result": {"list": list(mock_state["positions"]), "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created_orders.append(body)
                return {"retCode": 0, "result": {"orderId": f"m10-{len(created_orders)}"}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            env_path = os.path.join(td, "env.json")
            envelope_mod.write_envelope_atomic(env_path, env)

            # Preflight accepts $87.04, rejects $60 (< $70 floor), rejects $160 (> $150 max_nav).
            pre = envelope_mod.preflight_live_small_account(
                envelope_path=env_path, state_dir=td, expected_profile=prof, now_utc=self.now
            )
            self.assertEqual(pre["event"], "live_small_preflight_ok")
            self.assertEqual(pre["profile"], "main_b_micro_10c")
            self.assertAlmostEqual(pre["live_equity_usd"], 87.04)

            mock_state["equity"] = "60.0"
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(
                    envelope_path=env_path, state_dir=td, expected_profile=prof, now_utc=self.now
                )
            mock_state["equity"] = "160.0"
            with self.assertRaises(RiskRejectionError):
                envelope_mod.preflight_live_small_account(
                    envelope_path=env_path, state_dir=td, expected_profile=prof, now_utc=self.now
                )
            mock_state["equity"] = "87.04"

            # Cold-start live rebalance even with default initial_nav_usd=5000.0 initializes peak=87.04
            # and submits exact 10 PostOnly orders (5 Buy + 5 Sell, zero BTC/ETH, each >= $5 and <= $18).
            rec = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.LIVE_SMALL,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap,
                envelope=env,
                confirm_live_small=True,
                now_utc=self.now,
            )
            self.assertEqual(rec["event"], "rebalance_executed")
            self.assertEqual(len(created_orders), 10)
            self.assertEqual(sum(1 for o in created_orders if o["side"] == "Buy"), 5)
            self.assertEqual(sum(1 for o in created_orders if o["side"] == "Sell"), 5)
            self.assertNotIn("BTCUSDT", {o["symbol"] for o in created_orders})
            self.assertNotIn("ETHUSDT", {o["symbol"] for o in created_orders})
            for o in created_orders:
                notional = float(o["qty"]) * float(o["price"])
                self.assertGreaterEqual(notional, 5.0)
                self.assertLessEqual(notional, 18.0)

            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st.peak_equity_usd, 87.04)
            self.assertTrue(st.live_initialized)

            # Risk limits: micro_10c intraday kill-switch is 15% (not 10%): -12% DD does NOT latch pause, -16% DOES!
            guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
            st_12 = RuntimeState(
                mode=ExecutionMode.LIVE_SMALL.value,
                profile=prof.value,
                equity_usd=87.04 * 0.88,
                peak_equity_usd=87.04,
                day_peak_equity_usd=87.04,
            )
            dec_12 = guard.evaluate_intraday_risk(st_12, {})
            self.assertFalse(dec_12.latch_pause)
            st_16 = RuntimeState(
                mode=ExecutionMode.LIVE_SMALL.value,
                profile=prof.value,
                equity_usd=87.04 * 0.84,
                peak_equity_usd=87.04,
                day_peak_equity_usd=87.04,
            )
            dec_16 = guard.evaluate_intraday_risk(st_16, {})
            self.assertTrue(dec_16.latch_pause)
            self.assertEqual(dec_16.action, "kill_switch_flatten")

    def test_main_b_micro_10c_verifies_live_lot_tradability_reselects_and_fails_closed(self) -> None:
        # Codex P2 exact scenario: at $70 NAV (leg=$6.58), a symbol priced at $3.50 with qtyStep=1
        # and minNotional=$5 rounds down to 1 unit = $3.50 < $5.00. Runtime MUST skip it,
        # re-select the next tradeable coin to emit exact 5L+5S=10 orders, and fail closed if <5 exist!
        snap_raw = _make_synthetic_snapshot(self.now, n_syms=40)
        micro_insts = {
            s: InstrumentMeta(
                symbol=im.symbol,
                bybit_symbol=im.bybit_symbol,
                status=im.status,
                qty_step="0.001",
                min_order_qty=0.001,
                min_notional_usd=5.0,
                tick_size=im.tick_size,
            )
            for s, im in snap_raw.instruments.items()
        }
        # Find the top-ranked micro long on this snapshot and make it untradable at $70 ($3.50, step=1)
        base_res = compute_target_weights(snap_raw.series_by_symbol, StrategyProfile.MAIN_B_MICRO_10C)
        top_long = next(s for s, w in base_res.target_weights.items() if w > 0.0)
        reselect_bbo = {**snap_raw.live_bbo, top_long: (3.499, 3.501)}
        reselect_insts = {
            **micro_insts,
            top_long: InstrumentMeta(
                symbol=top_long,
                bybit_symbol=BYBIT_SYMBOL_MAP[top_long],
                status="Trading",
                qty_step="1",
                min_order_qty=1.0,
                min_notional_usd=5.0,
                tick_size="0.001",
            ),
        }
        snap_reselect = LiveMarketSnapshot(
            fetched_at_utc=snap_raw.fetched_at_utc,
            last_closed_day_ms=snap_raw.last_closed_day_ms,
            series_by_symbol=snap_raw.series_by_symbol,
            live_bbo=reselect_bbo,
            instruments=reselect_insts,
            recent_funding_24h=snap_raw.recent_funding_24h,
        )

        with tempfile.TemporaryDirectory() as td1:
            rec = run_rebalance_cycle(
                state_dir=td1,
                mode=ExecutionMode.SHADOW,
                profile=StrategyProfile.MAIN_B_MICRO_10C,
                initial_nav_usd=70.0,
                snapshot=snap_reselect,
                now_utc=self.now,
            )
            self.assertEqual(rec["event"], "rebalance_executed")
            submitted = rec["submitted_orders"]
            self.assertEqual(len(submitted), 10)
            self.assertEqual(sum(1 for o in submitted if o["side"] == "Buy"), 5)
            self.assertEqual(sum(1 for o in submitted if o["side"] == "Sell"), 5)
            self.assertNotIn(top_long, {o["symbol"] for o in submitted})

        # Fail closed when ALL symbols fail min-lot tradability at $70 NAV (cannot form 5L+5S)
        all_untradable_bbo = {s: (3.499, 3.501) for s in snap_raw.live_bbo}
        all_untradable_insts = {
            s: InstrumentMeta(
                symbol=s,
                bybit_symbol=BYBIT_SYMBOL_MAP[s],
                status="Trading",
                qty_step="1",
                min_order_qty=1.0,
                min_notional_usd=5.0,
                tick_size="0.001",
            )
            for s in micro_insts
        }
        snap_impossible = LiveMarketSnapshot(
            fetched_at_utc=snap_raw.fetched_at_utc,
            last_closed_day_ms=snap_raw.last_closed_day_ms,
            series_by_symbol=snap_raw.series_by_symbol,
            live_bbo=all_untradable_bbo,
            instruments=all_untradable_insts,
            recent_funding_24h=snap_raw.recent_funding_24h,
        )
        with tempfile.TemporaryDirectory() as td2:
            with self.assertRaises(RiskRejectionError):
                run_rebalance_cycle(
                    state_dir=td2,
                    mode=ExecutionMode.SHADOW,
                    profile=StrategyProfile.MAIN_B_MICRO_10C,
                    initial_nav_usd=70.0,
                    snapshot=snap_impossible,
                    now_utc=self.now,
                )

    def test_main_b_micro_10c_3x_sizing_bounds_scale_up_and_risk_limits(self) -> None:
        from python.xs_multi_alpha.spec import (
            MICRO_10C_3X_TARGET_GROSS,
            MICRO_10C_EXCLUDED_SYMBOLS,
            build_frozen_spec,
        )

        # Preserve frozen hashes of 40-coin and 1x micro profiles while giving 3x its own committed hash.
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F),
            "b315d6afa424cba641a71b78831e012adefbcfa5357935b3247adff0e4c554f6",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C),
            "003d29943f485dd3eb242ae47226417e19e32c0f98d45c987b0cdd326d057253",
        )
        self.assertNotEqual(
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C_3X),
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C),
        )
        spec3 = build_frozen_spec(StrategyProfile.MAIN_B_MICRO_10C_3X)
        self.assertAlmostEqual(spec3["micro_10c"]["target_gross_leverage"], MICRO_10C_3X_TARGET_GROSS)
        self.assertAlmostEqual(spec3["risk_limits"]["max_gross_leverage"], 3.0)

        hmac_key = hashlib.sha256(b"monday-xs-micro10c-3x-fixture").hexdigest()
        prof = StrategyProfile.MAIN_B_MICRO_10C_3X

        # Envelope defaults pick 3.0x gross / 0.36 single coin; rejects out-of-range caps.
        with self.assertRaises(RiskRejectionError):
            envelope_mod.sign_live_small_envelope(
                profile=prof, account_id="uid-3x", max_nav_usd=150.0, max_order_usd=50.0, max_gross_leverage=3.5, hmac_secret=hmac_key, now_utc=self.now
            )
        with self.assertRaises(RiskRejectionError):
            envelope_mod.sign_live_small_envelope(
                profile=prof, account_id="uid-3x", max_nav_usd=40.0, max_order_usd=10.0, hmac_secret=hmac_key, now_utc=self.now
            )
        env = envelope_mod.sign_live_small_envelope(
            profile=prof,
            account_id="uid-3x",
            max_nav_usd=150.0,
            max_order_usd=54.0,
            ttl_days=30.0,
            hmac_secret=hmac_key,
            now_utc=self.now,
        )
        self.assertAlmostEqual(env.max_gross_leverage, 3.0)
        self.assertAlmostEqual(env.max_single_coin_weight, 0.36)

        # Live scale-up from existing 10 1x positions (~$8.1/coin on $86.82) to 3x (~$24.5/coin) in ONE pass!
        snap_raw = _make_synthetic_snapshot(self.now, n_syms=40)
        micro_insts = {
            s: InstrumentMeta(
                symbol=im.symbol,
                bybit_symbol=im.bybit_symbol,
                status=im.status,
                qty_step="0.001",
                min_order_qty=0.001,
                min_notional_usd=5.0,
                tick_size=im.tick_size,
            )
            for s, im in snap_raw.instruments.items()
        }
        snap = LiveMarketSnapshot(
            fetched_at_utc=snap_raw.fetched_at_utc,
            last_closed_day_ms=snap_raw.last_closed_day_ms,
            series_by_symbol=snap_raw.series_by_symbol,
            live_bbo=snap_raw.live_bbo,
            instruments=micro_insts,
            recent_funding_24h=snap_raw.recent_funding_24h,
        )
        res_1x = compute_target_weights(snap.series_by_symbol, StrategyProfile.MAIN_B_MICRO_10C)
        existing_pos = []
        for s, w in res_1x.target_weights.items():
            if abs(w) <= 1e-9:
                continue
            mid = 0.5 * (snap.live_bbo[s][0] + snap.live_bbo[s][1])
            q = round(abs(w) * 86.82 / mid, 3)
            existing_pos.append({
                "symbol": BYBIT_SYMBOL_MAP[s],
                "side": "Buy" if w > 0 else "Sell",
                "size": str(q),
                "positionIdx": 0,
                "avgPrice": f"{mid:.4f}",
                "markPrice": f"{mid:.4f}",
            })

        created_orders: list[dict] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-3x"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "86.82"}]}}
            if path == "/v5/position/list":
                if "symbol=BTCUSDT" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                return {"retCode": 0, "result": {"list": list(existing_pos), "nextPageCursor": ""}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created_orders.append(body)
                return {"retCode": 0, "result": {"orderId": f"m3x-{len(created_orders)}"}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            rec = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.LIVE_SMALL,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap,
                envelope=env,
                confirm_live_small=True,
                now_utc=self.now,
            )
            self.assertEqual(rec["event"], "rebalance_executed")
            self.assertEqual(rec["deferred_increase_orders"], 0)
            self.assertEqual(len(created_orders), 10)
            self.assertTrue(all(not o["reduceOnly"] for o in created_orders))
            for o in created_orders:
                self.assertNotIn(o["symbol"], MICRO_10C_EXCLUDED_SYMBOLS)
                add_notional = float(o["qty"]) * float(o["price"])
                # Adding ~2x ($16.3) on top of existing 1x ($8.2) -> final leg ~$24.5
                self.assertGreater(add_notional, 14.0)
                self.assertLess(add_notional, 19.0)

            # Verify 3x risk sentinel: -10% DD OK, -13% triggers halve, -26% triggers kill-switch!
            guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
            dummy_pos = {"SOLUSDT": PositionState("SOLUSDT", "SOLUSDT", 0.5, 50.0, 50.0, 50.0)}
            dec_ok = guard.evaluate_intraday_risk(
                RuntimeState(mode="live_small", profile=prof.value, equity_usd=90.0, peak_equity_usd=100.0, day_peak_equity_usd=100.0, positions=dummy_pos),
                {"SOLUSDT": (49.99, 50.01)},
            )
            self.assertEqual(dec_ok.action, "ok")
            dec_halve = guard.evaluate_intraday_risk(
                RuntimeState(mode="live_small", profile=prof.value, equity_usd=87.0, peak_equity_usd=100.0, day_peak_equity_usd=100.0, positions=dummy_pos),
                {"SOLUSDT": (49.99, 50.01)},
            )
            self.assertEqual(dec_halve.action, "emergency_halve")
            dec_kill = guard.evaluate_intraday_risk(
                RuntimeState(mode="live_small", profile=prof.value, equity_usd=74.0, peak_equity_usd=100.0, day_peak_equity_usd=100.0, positions=dummy_pos),
                {"SOLUSDT": (49.99, 50.01)},
            )
            self.assertTrue(dec_kill.latch_pause)
            self.assertEqual(dec_kill.action, "kill_switch_flatten")

    def test_postonly_chase_requotes_after_immediate_cancel_and_fills(self) -> None:
        # Exact Dec 17 1000PEPEUSDT scenario: Wave 1 PostOnly is immediately Cancelled,
        # Wave 2 refreshes BBO and fills cleanly -> rebalance_executed with 0 failed legs!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-requote-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ch1", max_nav_usd=5000.0, max_order_usd=1000.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "0.01", 0.01, 5.0, "0.01")
        intent = OrderIntent("SOLUSDT", "SOLUSDT", "Buy", 2.0, 200.0, 100.0, 99.98, 100.02, False, "daily_rebalance")

        created: list[dict] = []
        sleeps: list[float] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch1"}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created.append(body)
                return {"retCode": 0, "result": {"orderId": f"ord-{len(created)}"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=ord-1" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0", "cumExecFee": "0"}]}}
                if "orderId=ord-2" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "2.0", "avgPrice": "100.05", "cumExecFee": "0.04"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            ledger = os.path.join(td, "ledger.jsonl")
            broker = BybitV5LiveSmallBroker(guard)
            receipts = broker.submit_orders(
                [intent],
                {"SOLUSDT": inst},
                self.now,
                4000.0,
                audit_ledger_path=ledger,
                chase_policy=PostOnlyChasePolicy(max_post_only_attempts=3, wait_seconds=5.0, fallback_to_ioc=True),
                bbo_fetcher=lambda syms: {"SOLUSDT": (100.05, 100.07)},
                sleep_fn=lambda s: sleeps.append(s),
            )
            self.assertEqual(len(created), 2)
            self.assertEqual(created[0]["timeInForce"], "PostOnly")
            self.assertEqual(created[0]["price"], "99.98")
            self.assertEqual(created[1]["timeInForce"], "PostOnly")
            self.assertEqual(created[1]["price"], "100.05")
            # Immediate cancel had no resting orders -> zero unnecessary wait!
            self.assertEqual(sleeps, [])
            self.assertEqual(len(receipts), 1)
            self.assertEqual(receipts[0].order_status, "Filled")
            self.assertAlmostEqual(receipts[0].qty, 2.0, places=6)
            self.assertAlmostEqual(receipts[0].fill_price, 100.05, places=6)
            self.assertAlmostEqual(float(receipts[0].fee_usd or 0.0), 0.04, places=6)

    def test_postonly_chase_partial_fill_cancel_race_and_ioc_fallback(self) -> None:
        # Wave 1 partially fills 0.80, cancel race fills another 0.40 (total 1.20),
        # Wave 2 PostOnly rests unfilled and gets cancelled, final IOC fills remaining 0.80!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-ioc-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ch2", max_nav_usd=5000.0, max_order_usd=1000.0, max_slippage_bps=25.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "0.01", 0.01, 5.0, "0.01")
        intent = OrderIntent("SOLUSDT", "SOLUSDT", "Buy", 2.0, 200.0, 100.0, 99.98, 100.02, False, "daily_rebalance")

        created: list[dict] = []
        cancelled: list[str] = []
        ord1_polls = [0]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch2"}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created.append(body)
                return {"retCode": 0, "result": {"orderId": f"ord-{len(created)}"}}
            if path == "/v5/order/cancel":
                body = json.loads(body_or_query)
                cancelled.append(body["orderId"])
                return {"retCode": 0, "result": {"orderId": body["orderId"]}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=ord-1" in body_or_query:
                    ord1_polls[0] += 1
                    if ord1_polls[0] <= 2:
                        return {"retCode": 0, "result": {"list": [{"orderStatus": "PartiallyFilled", "cumExecQty": "0.80", "avgPrice": "100.00", "cumExecFee": "0.016"}]}}
                    # Cancel race filled an extra 0.40 -> cumExecQty=1.20 before cancel took effect!
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "1.20", "avgPrice": "100.00", "cumExecFee": "0.024"}]}}
                if "orderId=ord-2" in body_or_query:
                    if "ord-2" in cancelled:
                        return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0", "cumExecFee": "0"}]}}
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0", "cumExecFee": "0"}]}}
                if "orderId=ord-3" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "0.80", "avgPrice": "100.10", "cumExecFee": "0.044"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            ledger = os.path.join(td, "ledger.jsonl")
            broker = BybitV5LiveSmallBroker(guard)
            receipts = broker.submit_orders(
                [intent],
                {"SOLUSDT": inst},
                self.now,
                4000.0,
                audit_ledger_path=ledger,
                chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=1.0, fallback_to_ioc=True),
                bbo_fetcher=lambda syms: {"SOLUSDT": (100.04, 100.06)},
                sleep_fn=lambda _: None,
            )
            self.assertEqual(cancelled, ["ord-1", "ord-2"])
            self.assertEqual(len(created), 3)
            # Wave 2 must only order the exact remaining 0.80 (never double-ordering cancel-race fill!)
            self.assertEqual(created[1]["qty"], "0.80")
            self.assertEqual(created[1]["timeInForce"], "PostOnly")
            # Wave 3 IOC fallback must order 0.80 at slippage-capped limit <= 100.05 * 1.0025 = 100.30
            self.assertEqual(created[2]["qty"], "0.80")
            self.assertEqual(created[2]["timeInForce"], "IOC")
            self.assertEqual(created[2]["price"], "100.30")
            self.assertEqual(len(receipts), 1)
            r = receipts[0]
            self.assertEqual(r.order_status, "Filled")
            self.assertAlmostEqual(r.qty, 2.0, places=6)
            expected_vwap = (1.20 * 100.00 + 0.80 * 100.10) / 2.0
            self.assertAlmostEqual(r.fill_price, expected_vwap, places=6)
            self.assertAlmostEqual(float(r.fee_usd or 0.0), 0.068, places=6)

    def test_postonly_chase_rejects_wide_spread_and_envelope_expiry_fail_closed(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-guard-fixture").hexdigest()
        env = _valid_envelope(
            prof,
            self.now,
            secret=hmac_key,
            account_id="uid-ch3",
            max_nav_usd=5000.0,
            max_order_usd=1000.0,
            max_slippage_bps=20.0,
            expires_at_utc=(self.now + datetime.timedelta(seconds=30)).isoformat(),
        )
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "0.01", 0.01, 5.0, "0.01")
        intent = OrderIntent("SOLUSDT", "SOLUSDT", "Buy", 1.0, 100.0, 100.0, 99.98, 100.02, False, "daily_rebalance")

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch3"}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "ord-c1"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0"}]}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            broker = BybitV5LiveSmallBroker(guard)
            # 1) Fresh BBO spread widens to 50bp (> 20bp max_slippage_bps) -> fail closed BEFORE wave 2!
            with self.assertRaises(RiskRejectionError):
                broker.submit_orders(
                    [intent],
                    {"SOLUSDT": inst},
                    self.now,
                    4000.0,
                    chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=0.0, fallback_to_ioc=True),
                    bbo_fetcher=lambda syms: {"SOLUSDT": (99.75, 100.25)},
                    sleep_fn=lambda _: None,
                )

            # 2) Envelope expires between wave 1 and wave 2 -> fail closed BEFORE wave 2!
            ticks = iter([
                self.now,
                self.now + datetime.timedelta(seconds=5),
                self.now + datetime.timedelta(seconds=45),  # expired!
            ])
            with self.assertRaises(RiskRejectionError):
                broker.submit_orders(
                    [intent],
                    {"SOLUSDT": inst},
                    None,
                    4000.0,
                    clock=lambda: next(ticks),
                    chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=0.0, fallback_to_ioc=True),
                    bbo_fetcher=lambda syms: {"SOLUSDT": (99.98, 100.02)},
                    sleep_fn=lambda _: None,
                )

    def test_postonly_chase_incomplete_ioc_stays_incomplete_and_preserves_retry(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-fail-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ch4", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch4"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "4000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                return {"retCode": 0, "result": {"orderId": "ord-fail"}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            rec = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.LIVE_SMALL,
                profile=prof,
                initial_nav_usd=4000.0,
                snapshot=snap,
                envelope=env,
                confirm_live_small=True,
                now_utc=self.now,
                chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=0.0, fallback_to_ioc=True),
                bbo_fetcher=lambda syms: {s: snap.live_bbo[s] for s in syms},
                sleep_fn=lambda _: None,
            )
            self.assertEqual(rec["event"], "rebalance_incomplete_orders")
            self.assertGreater(rec["failed_orders_count"], 0)
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st = RuntimeState.from_dict(json.load(f))
            self.assertIsNone(st.last_rebalance_day_utc)

    def test_postonly_chase_refuses_replacement_on_unconfirmed_cancel_and_preserves_partial_ioc_incomplete(self) -> None:
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-p1-codex-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ch5", max_nav_usd=5000.0, max_order_usd=1000.0)
        guard = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=env, confirm_live_small=True, hmac_secret=hmac_key)
        inst = InstrumentMeta("SOLUSDT", "SOLUSDT", "Trading", "0.01", 0.01, 5.0, "0.01")
        intent = OrderIntent("SOLUSDT", "SOLUSDT", "Buy", 2.0, 200.0, 100.0, 99.98, 100.02, False, "daily_rebalance")

        # 1) P1-1: Cancel readback stays "New" -> MUST NOT submit a replacement order (no double-order!).
        created_stuck: list[dict] = []

        def fake_stuck(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch5"}}
            if path == "/v5/order/create":
                created_stuck.append(json.loads(body_or_query))
                return {"retCode": 0, "result": {"orderId": f"stuck-{len(created_stuck)}"}}
            if path == "/v5/order/cancel":
                return {"retCode": 0, "result": {"orderId": "stuck-1"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                return {"retCode": 0, "result": {"list": [{"orderStatus": "New", "cumExecQty": "0", "avgPrice": "0"}]}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_stuck
        ):
            broker = BybitV5LiveSmallBroker(guard)
            recs = broker.submit_orders(
                [intent],
                {"SOLUSDT": inst},
                self.now,
                4000.0,
                chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=0.0, fallback_to_ioc=True),
                bbo_fetcher=lambda syms: {"SOLUSDT": (99.98, 100.02)},
                sleep_fn=lambda _: None,
            )
            self.assertEqual(len(created_stuck), 1)
            self.assertEqual(recs[0].order_status, "CancelUnconfirmed")

        # 2) P1-2: Final IOC fills only 1.0 of 2.0 and terminates as "Cancelled" -> MUST remain "Cancelled"
        # so runner marks rebalance_incomplete_orders instead of advancing last_rebalance_day_utc!
        created_part: list[dict] = []

        def fake_partial_ioc(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch5"}}
            if path == "/v5/order/create":
                created_part.append(json.loads(body_or_query))
                return {"retCode": 0, "result": {"orderId": f"pioc-{len(created_part)}"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=pioc-1" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0"}]}}
                if "orderId=pioc-2" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "1.0", "avgPrice": "100.10", "cumExecFee": "0.055"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            raise AssertionError(f"unexpected {method} {path}")

        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_partial_ioc
        ):
            broker = BybitV5LiveSmallBroker(guard)
            recs = broker.submit_orders(
                [intent],
                {"SOLUSDT": inst},
                self.now,
                4000.0,
                chase_policy=PostOnlyChasePolicy(max_post_only_attempts=1, wait_seconds=0.0, fallback_to_ioc=True),
                bbo_fetcher=lambda syms: {"SOLUSDT": (99.98, 100.02)},
                sleep_fn=lambda _: None,
            )
            self.assertEqual(len(created_part), 2)
            self.assertEqual(created_part[1]["timeInForce"], "IOC")
            self.assertEqual(recs[0].order_status, "Cancelled")
            self.assertAlmostEqual(recs[0].qty, 1.0, places=6)

    def test_postonly_chase_aborts_before_next_wave_if_intraday_kill_switch_triggers(self) -> None:
        # P2-3: If equity drops -10% between waves, chase MUST abort and latch paused BEFORE wave 2!
        prof = StrategyProfile.MAIN_A_SIGNALNET_3F
        hmac_key = hashlib.sha256(b"monday-xs-chase-risk-wave-fixture").hexdigest()
        env = _valid_envelope(prof, self.now, secret=hmac_key, account_id="uid-ch6", max_nav_usd=5000.0, max_order_usd=1000.0)
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        wallet_calls = [0]
        create_calls = [0]

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-ch6"}}
            if path == "/v5/account/wallet-balance":
                wallet_calls[0] += 1
                # First call (initial sync): $4000; second call (before wave 2): $3500 (-12.5% DD -> kill-switch!)
                eq = "4000.0" if wallet_calls[0] == 1 else "3500.0"
                return {"retCode": 0, "result": {"list": [{"totalEquity": eq}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                create_calls[0] += 1
                return {"retCode": 0, "result": {"orderId": f"w-{create_calls[0]}"}}
            if path == "/v5/order/cancel-all":
                return {"retCode": 0, "result": {}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                if "orderId=" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0"}]}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": hmac_key, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with self.assertRaises(RiskRejectionError) as ctx:
                run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                    chase_policy=PostOnlyChasePolicy(max_post_only_attempts=2, wait_seconds=0.0, fallback_to_ioc=True),
                    bbo_fetcher=lambda syms: {s: snap.live_bbo[s] for s in syms},
                    sleep_fn=lambda _: None,
                )
            self.assertIn("intraday risk triggered", str(ctx.exception))
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st = RuntimeState.from_dict(json.load(f))
            self.assertTrue(st.paused)

    def test_full_market_oi_mom_spec_and_pure_crypto_filter(self) -> None:
        from python.xs_multi_alpha.spec import (
            FULL_MARKET_OI_MOM_V1_PARAMS,
            is_full_market_oi_mom_profile,
            is_pure_crypto_symbol,
        )

        self.assertTrue(is_full_market_oi_mom_profile(StrategyProfile.FULL_MARKET_OI_MOM_V1))
        self.assertTrue(is_full_market_oi_mom_profile(StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100))
        self.assertFalse(is_full_market_oi_mom_profile(StrategyProfile.MAIN_B_ALLWEATHER_4F))
        self.assertEqual(FULL_MARKET_OI_MOM_V1_PARAMS.top_k_per_side, 15)
        self.assertEqual(FULL_MARKET_OI_MOM_V1_PARAMS.rebalance_cadence_days, 7)
        self.assertEqual(FULL_MARKET_OI_MOM_V1_PARAMS.short_fr24_floor_bps, -10.0)

        # Deterministic, distinct spec hashes
        h_v1 = spec_sha256(StrategyProfile.FULL_MARKET_OI_MOM_V1)
        h_m100 = spec_sha256(StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100)
        self.assertEqual(h_v1, spec_sha256(StrategyProfile.FULL_MARKET_OI_MOM_V1))
        self.assertNotEqual(h_v1, h_m100)
        self.assertNotEqual(h_v1, spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F))

        # Pure crypto filter excludes stables, commodities, and stock perps
        self.assertTrue(is_pure_crypto_symbol("BTCUSDT"))
        self.assertTrue(is_pure_crypto_symbol("1000PEPEUSDT"))
        self.assertFalse(is_pure_crypto_symbol("USDCUSDT"))
        self.assertFalse(is_pure_crypto_symbol("XAUTUSDT"))
        self.assertFalse(is_pure_crypto_symbol("NVDAUSDT"))
        self.assertFalse(is_pure_crypto_symbol("MSTRUSDT"))
        self.assertFalse(is_pure_crypto_symbol("AAPLSTOCKUSDT"))
        self.assertFalse(is_pure_crypto_symbol("BTCUSDC"))

    def test_full_market_oi_mom_ranking_short_funding_cap_and_dollar_neutrality(self) -> None:
        # Construct 60 synthetic dynamic symbols where the bottom-5 score coins have extreme negative
        # funding (-25bp/24h < -10bp/24h floor), so the short leg MUST skip them and pick the next shorts!
        n_syms = 60
        n_days = 40
        last_closed = compute_last_closed_utc_day_ms(self.now)
        day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))

        series: dict[str, DailySeries] = {}
        bbo: dict[str, tuple[float, float]] = {}
        insts: dict[str, InstrumentMeta] = {}
        rec_fr: dict[str, float] = {}

        for idx in range(n_syms):
            sym = f"DYN{idx:03d}USDT"
            # Monotonic ascending score with idx: idx=59 strongest (Long), idx=0 weakest (Short)
            drift = (idx - n_syms / 2.0) * 0.0006
            oi_drift = (idx - n_syms / 2.0) * 0.0008
            px = 20.0 + idx * 0.5
            oi_val = 2_000_000.0
            closes, highs, ois, turns, prems, fr_bb, fr_bn = [], [], [], [], [], [], []
            for d in range(n_days):
                wave = 0.01 * math.sin(0.5 * d + idx)
                px = max(1.0, px * (1.0 + drift + wave))
                oi_val = max(10_000.0, oi_val * (1.0 + oi_drift))
                closes.append(px)
                highs.append(px * 1.01)
                ois.append(oi_val)
                turns.append(12_000_000.0)  # >= $5M floor
                prems.append((idx - n_syms / 2.0) * 0.0001)
                # Bottom 5 weakest symbols have severe negative funding (-25bp/24h) -> must be blocked from shorting!
                if idx < 5:
                    f_rate = -0.0025
                else:
                    f_rate = (idx - n_syms / 2.0) * 0.000015  # well above -10bp/24h floor
                fr_bb.append(f_rate)
                fr_bn.append(float("nan"))  # zero Binance dependency
            series[sym] = DailySeries(
                symbol=sym,
                day_ts_ms=day_grid,
                high=tuple(highs),
                close=tuple(closes),
                oi_contracts=tuple(ois),
                fr_bybit_daily=tuple(fr_bb),
                fr_binance_daily=tuple(fr_bn),
                turnover_usd=tuple(turns),
                premium_daily=tuple(prems),
            )
            mid = closes[-1]
            bbo[sym] = (mid * 0.9999, mid * 1.0001)
            insts[sym] = InstrumentMeta(sym, sym, "Trading", "0.01", 0.01, 5.0, "0.001")
            rec_fr[sym] = fr_bb[-1]

        # Add a non-crypto perp and an illiquid coin (<$5M turnover) that must both be ignored!
        series["XAUTUSDT"] = series["DYN059USDT"]
        low_turn_src = series["DYN058USDT"]
        series["ILLIQUSDT"] = DailySeries(
            symbol="ILLIQUSDT",
            day_ts_ms=low_turn_src.day_ts_ms,
            high=low_turn_src.high,
            close=low_turn_src.close,
            oi_contracts=low_turn_src.oi_contracts,
            fr_bybit_daily=low_turn_src.fr_bybit_daily,
            fr_binance_daily=low_turn_src.fr_binance_daily,
            turnover_usd=(1_000_000.0,) * n_days,
            premium_daily=low_turn_src.premium_daily,
        )

        res = compute_target_weights(
            series,
            StrategyProfile.FULL_MARKET_OI_MOM_V1,
            apply_deadband=False,
        )
        self.assertEqual(res.valid_symbol_count, 60)
        longs = {s: w for s, w in res.target_weights.items() if w > 0.0}
        shorts = {s: w for s, w in res.target_weights.items() if w < 0.0}
        self.assertEqual(len(longs), 15)
        self.assertEqual(len(shorts), 15)
        self.assertAlmostEqual(sum(longs.values()), 0.5, places=6)
        self.assertAlmostEqual(sum(-w for w in shorts.values()), 0.5, places=6)
        self.assertLessEqual(max(abs(w) for w in res.target_weights.values()), 0.08 + 1e-9)
        self.assertEqual(res.target_weights.get("XAUTUSDT", 0.0), 0.0)
        self.assertEqual(res.target_weights.get("ILLIQUSDT", 0.0), 0.0)
        # Critical short-funding-cap check: DYN000..DYN004 (-25bp/24h) MUST NEVER be shorted!
        for bad_idx in range(5):
            self.assertEqual(res.target_weights.get(f"DYN{bad_idx:03d}USDT", 0.0), 0.0)
        # Next weakest coins (DYN005..DYN019) SHOULD be shorted
        for ok_idx in range(5, 15):
            self.assertLess(res.target_weights[f"DYN{ok_idx:03d}USDT"], 0.0)

        # Micro-100 profile selects 5L + 5S at 0.94x gross
        res_m = compute_target_weights(
            series,
            StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100,
            apply_deadband=False,
        )
        longs_m = {s: w for s, w in res_m.target_weights.items() if w > 0.0}
        shorts_m = {s: w for s, w in res_m.target_weights.items() if w < 0.0}
        self.assertEqual(len(longs_m), 5)
        self.assertEqual(len(shorts_m), 5)
        self.assertAlmostEqual(sum(longs_m.values()), 0.47, places=6)
        self.assertAlmostEqual(sum(-w for w in shorts_m.values()), 0.47, places=6)

    def test_full_market_oi_mom_weekly_cadence_and_dynamic_monitor(self) -> None:
        # Day 0 executes rebalance; Day 3 skips via weekly 7d cadence; Day 7 executes rotation!
        def _make_fm_snap(now_dt: datetime.datetime) -> LiveMarketSnapshot:
            n_syms = 50
            n_days = 40
            last_closed = compute_last_closed_utc_day_ms(now_dt)
            day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))
            series: dict[str, DailySeries] = {}
            bbo: dict[str, tuple[float, float]] = {}
            insts: dict[str, InstrumentMeta] = {}
            rec_fr: dict[str, float] = {}
            for idx in range(n_syms):
                sym = f"FM{idx:03d}USDT"
                drift = (idx - n_syms / 2.0) * 0.002
                px = 15.0 + idx * 0.4
                oi_val = 2_000_000.0
                closes, highs, ois, turns, prems, fr_bb, fr_bn = [], [], [], [], [], [], []
                for d in range(n_days):
                    px = max(1.0, px * (1.0 + drift + 0.008 * math.sin(0.4 * d + idx)))
                    oi_val = max(10_000.0, oi_val * (1.0 + drift))
                    closes.append(px)
                    highs.append(px * 1.01)
                    ois.append(oi_val)
                    turns.append(10_000_000.0)
                    prems.append(drift * 0.05)
                    fr_bb.append(0.0001)
                    fr_bn.append(float("nan"))
                series[sym] = DailySeries(
                    symbol=sym,
                    day_ts_ms=day_grid,
                    high=tuple(highs),
                    close=tuple(closes),
                    oi_contracts=tuple(ois),
                    fr_bybit_daily=tuple(fr_bb),
                    fr_binance_daily=tuple(fr_bn),
                    turnover_usd=tuple(turns),
                    premium_daily=tuple(prems),
                )
                mid = closes[-1]
                bbo[sym] = (mid * 0.9999, mid * 1.0001)
                insts[sym] = InstrumentMeta(sym, sym, "Trading", "0.01", 0.01, 5.0, "0.001")
                rec_fr[sym] = 0.0001
            return LiveMarketSnapshot(
                fetched_at_utc=now_dt,
                last_closed_day_ms=last_closed,
                series_by_symbol=series,
                live_bbo=bbo,
                instruments=insts,
                recent_funding_24h=rec_fr,
            )

        prof = StrategyProfile.FULL_MARKET_OI_MOM_V1
        day0 = datetime.datetime(2026, 12, 10, 0, 10, tzinfo=datetime.timezone.utc)
        day3 = day0 + datetime.timedelta(days=3)
        day7 = day0 + datetime.timedelta(days=7)

        with tempfile.TemporaryDirectory() as td:
            # 1) Day 0: cold-start weekly rebalance executes (30 orders = 15L + 15S)
            snap0 = _make_fm_snap(day0)
            r0 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap0,
                now_utc=day0,
            )
            self.assertEqual(r0["event"], "rebalance_executed")
            self.assertEqual(r0["orders_submitted"], 30)

            # 2) Intraday monitor works cleanly on dynamic non-Canon-40 symbols
            mon = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo=snap0.live_bbo,
                instruments=snap0.instruments,
                now_utc=day0 + datetime.timedelta(hours=4),
            )
            self.assertEqual(mon["action"], "ok")

            # 3) Day 3: skipped by 7-day cadence, BUT MUST advance daily risk anchors (daily_refs_day_utc,
            #    reset halved_today) AND settle offline Shadow funding on held positions!
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_pre3 = RuntimeState.from_dict(json.load(f))
            st_pre3.halved_today = True
            st_pre3.stopped_symbols_today = ["FM000USDT"]
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_pre3.to_dict(), f)

            snap3 = _make_fm_snap(day3)
            r3 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap3,
                now_utc=day3,
            )
            self.assertEqual(r3["event"], "rebalance_skipped_cadence")
            self.assertEqual(r3["days_since_rebalance"], 3)
            self.assertEqual(r3["rebalance_cadence_days"], 7)
            self.assertEqual(r3["daily_refs_day_utc"], "2026-12-12")
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_post3 = RuntimeState.from_dict(json.load(f))
            self.assertFalse(st_post3.halved_today)
            self.assertEqual(st_post3.stopped_symbols_today, [])
            self.assertEqual(st_post3.daily_refs_day_utc, "2026-12-12")
            self.assertEqual(st_post3.funding_epoch_start_ms, snap3.last_closed_day_ms + DAY_MS)

            # 4) Deadband with one-sided drift MUST remain strictly dollar-neutral!
            res_base = compute_target_weights(
                snap3.series_by_symbol, prof, apply_deadband=False
            )
            drifted_live = {
                s: (w + 0.007 if w > 0.0 else w)
                for s, w in res_base.target_weights.items()
            }
            res_db = compute_target_weights(
                snap3.series_by_symbol,
                prof,
                prev_live_weights=drifted_live,
                apply_deadband=True,
            )
            l_db = sum(w for w in res_db.target_weights.values() if w > 0.0)
            s_db = sum(-w for w in res_db.target_weights.values() if w < 0.0)
            self.assertAlmostEqual(l_db, s_db, places=6)
            self.assertLessEqual(l_db + s_db, 1.0 + 1e-6)

            # 5) Day 7: weekly rebalance executes again!
            snap7 = _make_fm_snap(day7)
            r7 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap7,
                now_utc=day7,
            )
            self.assertEqual(r7["event"], "rebalance_executed")

    def test_full_market_oi_mom_short_oi7d_cap_and_short_only_hard_stop(self) -> None:
        # 1) Verify all 5 Canon-40 profiles keep their exact frozen spec_sha256 unchanged!
        from python.xs_multi_alpha.spec import spec_sha256

        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_A_SIGNALNET_3F),
            "a3f17fdaabb927dbdadff08904cb13b997e431212a7cbb5734555cc2b3f2e49a",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_ALLWEATHER_4F),
            "b315d6afa424cba641a71b78831e012adefbcfa5357935b3247adff0e4c554f6",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C),
            "003d29943f485dd3eb242ae47226417e19e32c0f98d45c987b0cdd326d057253",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.MAIN_B_MICRO_10C_3X),
            "f809bfb31e3186baba8fb6a6a0e18c8e8edb16d76716bd97296b1ef05c449a91",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.SOLO_CARRY7D),
            "0d6b7788d25c55d450cd2602b0f570b3cc9820e82100a1fd3c6f02928365583b",
        )

        # 2) Short OI-accumulation guard: a bottom-scored coin with +30% 7d coin-OI surge (benign funding)
        #    MUST NOT be placed in the short leg of full_market_oi_mom_v1.
        n_syms = 60
        n_days = 40
        last_closed = compute_last_closed_utc_day_ms(self.now)
        day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))
        series: dict[str, DailySeries] = {}
        for idx in range(n_syms):
            sym = f"OIG{idx:03d}USDT"
            drift = (idx - n_syms / 2.0) * 0.0008
            px = 20.0 + idx * 0.5
            oi_val = 2_000_000.0
            closes, highs, ois, turns, prems, fr_bb, fr_bn = [], [], [], [], [], [], []
            for d in range(n_days):
                px = max(1.0, px * (1.0 + drift + 0.008 * math.sin(0.5 * d + idx)))
                # Weakest coin idx=0 has huge -30d price crash & negative prem (bottom composite score),
                # YET its 7d coin-OI surges +35% over the last 7 days -> must be excluded from shorts!
                if idx == 0 and d >= n_days - 7:
                    oi_val *= 1.045  # ~+36% over 7 days
                else:
                    oi_val = max(10_000.0, oi_val * (1.0 + (idx - n_syms / 2.0) * 0.0005))
                closes.append(px)
                highs.append(px * 1.01)
                ois.append(oi_val)
                turns.append(12_000_000.0)
                prems.append(-0.008 if idx == 0 else (idx - n_syms / 2.0) * 0.0001)
                fr_bb.append(0.0001)
                fr_bn.append(float("nan"))
            series[sym] = DailySeries(
                symbol=sym,
                day_ts_ms=day_grid,
                high=tuple(highs),
                close=tuple(closes),
                oi_contracts=tuple(ois),
                fr_bybit_daily=tuple(fr_bb),
                fr_binance_daily=tuple(fr_bn),
                turnover_usd=tuple(turns),
                premium_daily=tuple(prems),
            )

        res = compute_target_weights(series, StrategyProfile.FULL_MARKET_OI_MOM_V1, apply_deadband=False)
        self.assertEqual(res.target_weights["OIG000USDT"], 0.0)
        self.assertLess(res.target_weights["OIG001USDT"], 0.0)

        # 3) Short-only 35% intraday catastrophe stop on full_market_oi_mom_v1:
        #    - Long leg dropping -36% intraday -> NOT stopped (no long shakeout churn!)
        #    - Short leg rallying +26% intraday -> NOT stopped (under 35% catastrophe bar)
        #    - Short leg rallying +36% intraday -> STOPPED fail-closed!
        guard_fm = RiskGuard(ExecutionMode.SHADOW, StrategyProfile.FULL_MARKET_OI_MOM_V1)
        st = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=StrategyProfile.FULL_MARKET_OI_MOM_V1.value,
            equity_usd=5000.0,
            peak_equity_usd=5000.0,
            day_peak_equity_usd=5000.0,
            positions={
                "LONGCOINUSDT": PositionState("LONGCOINUSDT", "LONGCOINUSDT", 1.0, 100.0, 100.0, 100.0),
                "SHORTCOINUSDT": PositionState("SHORTCOINUSDT", "SHORTCOINUSDT", -1.0, 100.0, 100.0, 100.0),
            },
        )
        # Long -36% + Short +26% -> both within short-only 35% stop (and portfolio DD is only $62 / $5000 = 1.24% < 6%)
        dec_ok = guard_fm.evaluate_intraday_risk(
            st,
            {"LONGCOINUSDT": (63.99, 64.01), "SHORTCOINUSDT": (125.99, 126.01)},
        )
        self.assertEqual(dec_ok.action, "ok")

        # Short +36% -> triggers single_coin_stop ONLY on SHORTCOINUSDT (never LONGCOINUSDT)
        dec_stop = guard_fm.evaluate_intraday_risk(
            st,
            {"LONGCOINUSDT": (63.99, 64.01), "SHORTCOINUSDT": (135.99, 136.01)},
        )
        self.assertEqual(dec_stop.action, "single_coin_stop")
        self.assertEqual(dec_stop.triggered_symbols, ("SHORTCOINUSDT",))

        # Canon-40 MUST retain symmetric 25% long+short stop!
        guard_c40 = RiskGuard(ExecutionMode.SHADOW, StrategyProfile.MAIN_B_ALLWEATHER_4F)
        st_c40 = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=StrategyProfile.MAIN_B_ALLWEATHER_4F.value,
            equity_usd=5000.0,
            peak_equity_usd=5000.0,
            day_peak_equity_usd=5000.0,
            positions={"BTCUSDT": PositionState("BTCUSDT", "BTCUSDT", 0.001, 100000.0, 100000.0, 100000.0)},
        )
        dec_c40 = guard_c40.evaluate_intraday_risk(st_c40, {"BTCUSDT": (73995.0, 74005.0)})
        self.assertEqual(dec_c40.action, "single_coin_stop")
        self.assertEqual(dec_c40.triggered_symbols, ("BTCUSDT",))

    def test_full_market_micro_100_inv_vol_min_notional_floor_prevents_dropped_leg(self) -> None:
        # Regression for live 2026-12-23 cold start at $92.22 NAV:
        # A high-volatility top-5 long (e.g. HOMEUSDT, vol14 ~ 18% vs peers ~ 3%) used to shrink to 4.78%
        # ($4.41 < $5.00 minNotional) under unconstrained inverse-vol and get silently dropped into 4L/5S.
        prof = StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100
        n_syms = 65
        n_days = 40
        last_closed = compute_last_closed_utc_day_ms(self.now)
        day_grid = tuple(last_closed - (n_days - 1 - i) * DAY_MS for i in range(n_days))
        series: dict[str, DailySeries] = {}
        bbo: dict[str, tuple[float, float]] = {}
        insts: dict[str, InstrumentMeta] = {}
        for idx in range(n_syms):
            sym = "HOMEUSDT" if idx == n_syms - 1 else f"MC{idx:03d}USDT"
            px = 0.007312 if sym == "HOMEUSDT" else (1.0 + idx * 0.15)
            oi_val = 5_000_000.0 / max(px, 1e-4)
            closes, highs, ois, turns, prems, fr_bb, fr_bn = [], [], [], [], [], [], []
            for d in range(n_days):
                if sym == "HOMEUSDT":
                    # Top composite momentum + huge 18% daily oscillation -> high vol14!
                    step_r = 0.035 + (0.17 if d % 2 == 0 else -0.13)
                else:
                    drift = (idx - n_syms / 2.0) * 0.0009
                    step_r = drift + 0.012 * math.sin(0.6 * d + idx)
                px = max(0.001, px * (1.0 + step_r))
                oi_val = max(1000.0, oi_val * (1.0 + (idx - n_syms / 2.0) * 0.0003))
                closes.append(px)
                highs.append(px * 1.01)
                ois.append(oi_val)
                turns.append(10_000_000.0)
                prems.append((idx - n_syms / 2.0) * 0.0002)
                fr_bb.append(0.0001)
                fr_bn.append(float("nan"))
            if sym == "HOMEUSDT":
                # Pin final close near $0.007312 with coarse qty_step=10 and $5 minNotional
                scale_end = 0.007312 / closes[-1]
                closes = [c * scale_end for c in closes]
                highs = [h * scale_end for h in highs]
                ois = [o / scale_end for o in ois]
            series[sym] = DailySeries(
                symbol=sym,
                day_ts_ms=day_grid,
                high=tuple(highs),
                close=tuple(closes),
                oi_contracts=tuple(ois),
                fr_bybit_daily=tuple(fr_bb),
                fr_binance_daily=tuple(fr_bn),
                turnover_usd=tuple(turns),
                premium_daily=tuple(prems),
            )
            mid = closes[-1]
            bbo[sym] = (mid * 0.9995, mid * 1.0005)
            insts[sym] = InstrumentMeta(
                symbol=sym,
                bybit_symbol=sym,
                status="Trading",
                qty_step="10" if sym == "HOMEUSDT" else "0.1",
                min_order_qty=10.0 if sym == "HOMEUSDT" else 0.1,
                min_notional_usd=5.0,
                tick_size="0.000001" if sym == "HOMEUSDT" else "0.0001",
            )
        snap = LiveMarketSnapshot(
            fetched_at_utc=self.now,
            last_closed_day_ms=last_closed,
            series_by_symbol=series,
            live_bbo=bbo,
            instruments=insts,
            recent_funding_24h={s: 0.0001 for s in series},
        )
        with tempfile.TemporaryDirectory() as td:
            rec = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=92.22,
                snapshot=snap,
                now_utc=self.now,
            )
            self.assertEqual(rec["event"], "rebalance_executed")
            # All 10 legs (5L + 5S) MUST clear $5 minNotional and be submitted without dropping HOMEUSDT!
            self.assertEqual(rec["orders_submitted"], 10)
            self.assertEqual(rec["confirmed_fills_count"], 10)
            buy_fills = [f for f in rec["fills"] if f["side"] == "Buy"]
            sell_fills = [f for f in rec["fills"] if f["side"] == "Sell"]
            self.assertEqual(len(buy_fills), 5)
            self.assertEqual(len(sell_fills), 5)
            home_fills = [f for f in buy_fills if f["symbol"] == "HOMEUSDT"]
            self.assertEqual(len(home_fills), 1)
            self.assertGreaterEqual(home_fills[0]["notional_usd"], 5.0)
            self.assertAlmostEqual(rec["target_long_gross"], 0.47, places=4)
            self.assertAlmostEqual(rec["target_short_gross"], 0.47, places=4)
            self.assertAlmostEqual(rec["target_net_exposure"], 0.0, places=4)

    def test_live_small_emergency_slippage_envelope_and_per_symbol_monitor_isolation(self) -> None:
        prof = StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100
        hmac_key = hashlib.sha256(b"monday-xs-emerg-slippage-isolation").hexdigest()
        signed_env = envelope_mod.sign_live_small_envelope(
            profile=prof,
            account_id="uid-micro-emerg",
            max_nav_usd=200.0,
            max_order_usd=28.0,
            ttl_days=14.0,
            hmac_secret=hmac_key,
            now_utc=self.now,
        )
        self.assertEqual(signed_env.max_slippage_bps, 35.0)
        self.assertEqual(signed_env.max_emergency_slippage_bps, 120.0)

        # Tampering max_emergency_slippage_bps MUST fail HMAC verification!
        tampered = LiveSmallEnvelope(**{**signed_env.__dict__, "max_emergency_slippage_bps": 150.0})
        g_bad = RiskGuard(
            ExecutionMode.LIVE_SMALL, prof, envelope=tampered, confirm_live_small=True, hmac_secret=hmac_key
        )
        with self.assertRaises(RiskRejectionError):
            g_bad.validate_activation(self.now, 92.0, authenticated_account_id="uid-micro-emerg")

        # Normal rebalance order with 60bp spread (> 35bp) MUST still be rejected fail-closed!
        g_ok = RiskGuard(
            ExecutionMode.LIVE_SMALL, prof, envelope=signed_env, confirm_live_small=True, hmac_secret=hmac_key
        )
        rebal_60bp = OrderIntent(
            "FIGHTUSDT", "FIGHTUSDT", "Buy", 100.0, 10.0, 0.10, 0.0997, 0.1003, False, "daily_rebalance"
        )
        with self.assertRaises(RiskRejectionError):
            g_ok.validate_orders_for_submission([rebal_60bp], 92.0, self.now, authenticated_account_id="uid-micro-emerg")

        # Monitor kill-switch flatten (-16% DD) across 2 positions:
        # - COIN_OK has 70bp spread (> 35bp normal cap, <= 120bp emergency cap) -> MUST flatten immediately!
        # - COIN_WIDE has 180bp spread (> 120bp emergency cap) -> deferred per-symbol without blocking COIN_OK!
        insts = {
            "COINOKUSDT": InstrumentMeta("COINOKUSDT", "COINOKUSDT", "Trading", "1", 1.0, 5.0, "0.0001"),
            "COINWIDEUSDT": InstrumentMeta("COINWIDEUSDT", "COINWIDEUSDT", "Trading", "1", 1.0, 5.0, "0.0001"),
        }
        live_positions = [
            {"symbol": "COINOKUSDT", "side": "Buy", "size": "100", "avgPrice": "0.10", "markPrice": "0.084", "positionIdx": 0},
            {"symbol": "COINWIDEUSDT", "side": "Buy", "size": "100", "avgPrice": "0.10", "markPrice": "0.084", "positionIdx": 0},
        ]
        submitted_syms: list[str] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-micro-emerg"}}
            if path == "/v5/order/realtime":
                if "orderId=ord-ok-1" in body_or_query:
                    return {
                        "retCode": 0,
                        "result": {
                            "list": [
                                {"orderStatus": "Filled", "cumExecQty": "100", "avgPrice": "0.0837", "cumExecFee": "0.0046"}
                            ]
                        },
                    }
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/cancel-all":
                return {"retCode": 0, "result": {}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "83.50"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": list(live_positions)}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                submitted_syms.append(body["symbol"])
                # Remove flattened COINOKUSDT from live positions readback
                live_positions[:] = [p for p in live_positions if p["symbol"] != body["symbol"]]
                return {"retCode": 0, "result": {"orderId": "ord-ok-1"}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {
            "BYBIT_API_KEY": "k",
            "BYBIT_API_SECRET": "s",
            "MONDAY_ENVELOPE_HMAC_KEY": hmac_key,
        }
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                st0 = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=prof.value,
                    equity_usd=100.0,
                    peak_equity_usd=100.0,
                    day_peak_equity_usd=100.0,
                    live_initialized=True,
                    positions={
                        "COINOKUSDT": PositionState("COINOKUSDT", "COINOKUSDT", 100.0, 0.10, 0.10, 0.10),
                        "COINWIDEUSDT": PositionState("COINWIDEUSDT", "COINWIDEUSDT", 100.0, 0.10, 0.10, 0.10),
                    },
                )
                with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st0.to_dict(), f)
                rec_mon = run_monitor_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    live_bbo={
                        "COINOKUSDT": (0.08370, 0.08430),    # ~71.4bp spread (<= 120bp)
                        "COINWIDEUSDT": (0.08320, 0.08480),  # ~190.5bp spread (> 120bp)
                    },
                    instruments=insts,
                    envelope=signed_env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(submitted_syms, ["COINOKUSDT"])
                self.assertTrue(rec_mon["paused"])
                self.assertEqual(rec_mon["confirmed_fills_count"], 1)
                self.assertEqual(rec_mon["residual_positions"], {"COINWIDEUSDT": 100.0})
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_after = RuntimeState.from_dict(json.load(f))
                self.assertAlmostEqual(st_after.cumulative_fees_usd, 0.0046, places=6)
                with open(os.path.join(td, "ledger.jsonl"), "r", encoding="utf-8") as f:
                    events = [json.loads(ln) for ln in f if ln.strip()]
                deferred = [e for e in events if e["event"] == "live_emergency_exit_deferred_gate"]
                self.assertEqual(len(deferred), 1)
                self.assertEqual(deferred[0]["symbol"], "COINWIDEUSDT")

    def test_full_market_daily_oi_aligns_end_of_day_00utc_snapshot_without_24h_lag(self) -> None:
        from python.xs_multi_alpha import market_data as md_mod

        last_closed = compute_last_closed_utc_day_ms(self.now)
        day_grid = (last_closed - 2 * DAY_MS, last_closed - DAY_MS, last_closed)
        captured_oi_urls: list[str] = []

        def fake_get(url: str, timeout_sec: float = 15.0, retries: int = 3) -> object:
            if "/v5/market/kline" in url:
                return {
                    "retCode": 0,
                    "result": {"list": [[str(t), "10", "12", "9", "11", "100", "9000000"] for t in day_grid]},
                }
            if "/v5/market/open-interest" in url:
                captured_oi_urls.append(url)
                # Bybit stamps point-in-time 00:00 UTC snapshots: end-of-day D is at timestamp D + DAY_MS!
                return {
                    "retCode": 0,
                    "result": {
                        "list": [
                            {"timestamp": str(day_grid[0] + DAY_MS), "openInterest": "101"},
                            {"timestamp": str(day_grid[1] + DAY_MS), "openInterest": "202"},
                            {"timestamp": str(day_grid[2] + DAY_MS), "openInterest": "303"},
                        ]
                    },
                }
            if "/v5/market/premium-index-price-kline" in url:
                return {
                    "retCode": 0,
                    "result": {"list": [[str(t), "0", "0", "0", "0.0005"] for t in day_grid]},
                }
            if "/v5/market/funding/history" in url:
                return {
                    "retCode": 0,
                    "result": {
                        "list": [{"fundingRateTimestamp": str(t + 8 * 3600_000), "fundingRate": "0.0001"} for t in day_grid]
                    },
                }
            raise AssertionError(f"unexpected url: {url}")

        with mock.patch.object(md_mod, "_http_get_json", side_effect=fake_get):
            _, ds, _ = md_mod._fetch_one_full_market_bybit_history("BTCUSDT", day_grid)
        self.assertEqual(len(captured_oi_urls), 1)
        self.assertIn(f"endTime={last_closed + DAY_MS}", captured_oi_urls[0])
        self.assertEqual(ds.oi_contracts, (101.0, 202.0, 303.0))

    def test_live_small_accumulates_cumulative_fees_and_syncs_positions_after_rebalance(self) -> None:
        prof = StrategyProfile.MAIN_B_ALLWEATHER_4F
        hmac_key = hashlib.sha256(b"monday-xs-post-rebal-sync-fees").hexdigest()
        env = _valid_envelope(
            prof, self.now, secret=hmac_key, account_id="uid-sync", max_nav_usd=5000.0, max_order_usd=1000.0
        )
        snap = _make_synthetic_snapshot(self.now, n_syms=30)
        exchange_positions: list[dict] = []

        def fake_signed(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-sync"}}
            if path == "/v5/order/realtime":
                if "orderId=" in body_or_query:
                    return {
                        "retCode": 0,
                        "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "1.0", "avgPrice": "100.0", "cumExecFee": "0.02"}]},
                    }
                return {"retCode": 0, "result": {"list": []}}
            if path == "/v5/order/cancel-all":
                return {"retCode": 0, "result": {}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "3999.50"}]}}
            if path == "/v5/position/list":
                if "symbol=BTCUSDT" in body_or_query:
                    return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                return {"retCode": 0, "result": {"list": list(exchange_positions)}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                exchange_positions.append(
                    {
                        "symbol": body["symbol"],
                        "side": body["side"],
                        "size": body["qty"],
                        "avgPrice": body["price"],
                        "markPrice": body["price"],
                        "positionIdx": 0,
                    }
                )
                return {"retCode": 0, "result": {"orderId": f"ord-{len(exchange_positions)}"}}
            raise AssertionError(f"unexpected {method} {path}")

        env_vars = {
            "BYBIT_API_KEY": "k",
            "BYBIT_API_SECRET": "s",
            "MONDAY_ENVELOPE_HMAC_KEY": hmac_key,
        }
        with mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_signed
        ):
            with tempfile.TemporaryDirectory() as td:
                rec = run_rebalance_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=4000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
                self.assertEqual(rec["event"], "rebalance_executed")
                self.assertGreater(rec["confirmed_fills_count"], 10)
                with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                    st_disk = RuntimeState.from_dict(json.load(f))
                # Immediately after rebalance (BEFORE any monitor tick!), state.json MUST have both
                # accumulated execution fees AND the newly opened exchange positions!
                self.assertAlmostEqual(
                    st_disk.cumulative_fees_usd, 0.02 * rec["confirmed_fills_count"], places=6
                )
                self.assertEqual(len(st_disk.positions), len(exchange_positions))

    def test_unified_dual_sleeve_single_account_breakout_overlay_preservation_and_exits(self) -> None:
        from python.xs_multi_alpha.market_data import (
            Breakout4hOverlaySnapshot,
            FOUR_H_MS,
            ONE_H_MS,
            compute_last_closed_4h_bar_open_ms,
        )
        from python.xs_multi_alpha.signals import Bar4hOverlaySeries
        from python.xs_multi_alpha.spec import spec_sha256

        # 1) All 7 existing profile spec_sha256 digests MUST remain strictly unchanged!
        self.assertEqual(
            spec_sha256(StrategyProfile.FULL_MARKET_OI_MOM_V1),
            "0c640b19f32d6d87631d8532d95b72e08fbd7cf9e4abec67aef7042c0d7042cc",
        )
        self.assertEqual(
            spec_sha256(StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100),
            "8a5792bcc3496c4aafaa19952a0680355ac8232715afeaea6bdd0227f5ca19d6",
        )

        prof = StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100
        hmac_key = hashlib.sha256(b"monday-xs-dual-sleeve-single-acct").hexdigest()
        signed_env = envelope_mod.sign_live_small_envelope(
            profile=prof,
            account_id="226708813",
            max_nav_usd=200.0,
            max_order_usd=50.0,
            ttl_days=14.0,
            hmac_secret=hmac_key,
            now_utc=self.now,
        )
        self.assertEqual(signed_env.max_gross_leverage, 1.46)
        self.assertEqual(signed_env.max_single_coin_weight, 0.28)
        self.assertEqual(signed_env.max_emergency_slippage_bps, 120.0)

        def _make_daily_and_4h(eval_dt: datetime.datetime, btc_bull: bool) -> tuple[LiveMarketSnapshot, Breakout4hOverlaySnapshot]:
            n_syms = 55
            n_days = 40
            last_d = compute_last_closed_utc_day_ms(eval_dt)
            day_grid = tuple(last_d - (n_days - 1 - i) * DAY_MS for i in range(n_days))
            series: dict[str, DailySeries] = {}
            bbo: dict[str, tuple[float, float]] = {}
            insts: dict[str, InstrumentMeta] = {}
            for idx in range(n_syms):
                sym = "DEMON01USDT" if idx == 27 else f"DU{idx:03d}USDT"
                px = 2.0 if sym == "DEMON01USDT" else (1.0 + idx * 0.1)
                oi_val = 5_000_000.0 / px
                closes, highs, ois, turns, prems, fr_bb, fr_bn = [], [], [], [], [], [], []
                for d in range(n_days):
                    # DEMON01USDT sits in middle of 30d XS score so Sleeve A does NOT pick it,
                    # allowing clean proof that Sleeve B opens DEMON01USDT and next week's Sleeve A
                    # rebalance preserves DEMON01USDT even if DEMON01USDT is NOT in Sleeve A Top-5!
                    drift = 0.0 if sym == "DEMON01USDT" else (idx - n_syms / 2.0) * 0.001
                    px = max(0.05, px * (1.0 + drift + 0.01 * math.sin(0.5 * d + idx)))
                    closes.append(px)
                    highs.append(px * 1.01)
                    ois.append(oi_val)
                    turns.append(10_000_000.0)
                    prems.append(0.0 if sym == "DEMON01USDT" else (idx - n_syms / 2.0) * 0.0001)
                    fr_bb.append(0.0001)
                    fr_bn.append(float("nan"))
                if sym == "DEMON01USDT":
                    closes[-1] = 2.0
                    highs[-1] = 2.02
                series[sym] = DailySeries(
                    symbol=sym,
                    day_ts_ms=day_grid,
                    high=tuple(highs),
                    close=tuple(closes),
                    oi_contracts=tuple(ois),
                    fr_bybit_daily=tuple(fr_bb),
                    fr_binance_daily=tuple(fr_bn),
                    turnover_usd=tuple(turns),
                    premium_daily=tuple(prems),
                )
                mid = closes[-1]
                bbo[sym] = (mid * 0.9995, mid * 1.0005)
                insts[sym] = InstrumentMeta(sym, sym, "Trading", "0.1", 0.1, 5.0, "0.0001")

            last_4h = compute_last_closed_4h_bar_open_ms(eval_dt)
            btc_grid = tuple(last_4h - (180 - 1 - i) * FOUR_H_MS for i in range(180))
            btc_closes = [48000.0] * 179 + ([50000.0] if btc_bull else [46500.0])
            btc_4h = Bar4hOverlaySeries(
                symbol="BTCUSDT",
                bar_ts_ms=btc_grid,
                high=tuple(c * 1.005 for c in btc_closes),
                low=tuple(c * 0.995 for c in btc_closes),
                close=tuple(btc_closes),
                turnover_usd=tuple([500_000_000.0] * 180),
                oi_contracts=tuple([50000.0] * 180),
                premium_close=tuple([0.0] * 180),
            )
            alt_grid = tuple(last_4h - (96 - 1 - i) * FOUR_H_MS for i in range(96))
            alt_4h: dict[str, Bar4hOverlaySeries] = {}
            for sym in series:
                mid = 0.5 * (bbo[sym][0] + bbo[sym][1])
                if sym == "DEMON01USDT":
                    # +55% 7d coin-OI surge, -4bp spot-led negative perp premium, breaking 14d high!
                    c_arr = [1.80] * 95 + [2.00]
                    h_arr = [1.85] * 95 + [2.02]
                    l_arr = [1.75] * 95 + [1.80]
                    oi_arr = [1_000_000.0] * 60 + [1_550_000.0] * 36
                    pr_arr = [-0.0004] * 96
                else:
                    c_arr = [mid] * 96
                    h_arr = [mid * 1.02] * 96
                    l_arr = [mid * 0.98] * 96
                    oi_arr = [2_000_000.0 / max(mid, 0.01)] * 96
                    pr_arr = [0.0005] * 96
                alt_4h[sym] = Bar4hOverlaySeries(
                    symbol=sym,
                    bar_ts_ms=alt_grid,
                    high=tuple(h_arr),
                    low=tuple(l_arr),
                    close=tuple(c_arr),
                    turnover_usd=tuple([2_000_000.0] * 96),
                    oi_contracts=tuple(oi_arr),
                    premium_close=tuple(pr_arr),
                )
            bbo_4h = {**bbo, "BTCUSDT": (49995.0, 50005.0)}
            insts_4h = {**insts, "BTCUSDT": InstrumentMeta("BTCUSDT", "BTCUSDT", "Trading", "0.001", 0.001, 5.0, "0.1")}
            d_snap = LiveMarketSnapshot(
                fetched_at_utc=eval_dt,
                last_closed_day_ms=last_d,
                series_by_symbol=series,
                live_bbo=bbo,
                instruments=insts,
                recent_funding_24h={s: 0.0001 for s in series},
            )
            bo_snap = Breakout4hOverlaySnapshot(
                fetched_at_utc=eval_dt,
                last_closed_4h_bar_ms=last_4h,
                btc_series=btc_4h,
                alt_series_by_symbol=alt_4h,
                live_bbo=bbo_4h,
                instruments=insts_4h,
            )
            return d_snap, bo_snap

        with tempfile.TemporaryDirectory() as td:
            # 2) Cold start at $91 NAV when BTC < 20d EMA: Sleeve A opens 5L/5S (10 legs), Sleeve B opens 0!
            d0, bo0_bear = _make_daily_and_4h(self.now, btc_bull=False)
            r0 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=91.0,
                snapshot=d0,
                breakout_snapshot=bo0_bear,
                now_utc=self.now,
            )
            self.assertEqual(r0["event"], "rebalance_executed")
            self.assertEqual(r0["confirmed_fills_count"], 10)
            self.assertFalse(r0["breakout_overlay"]["btc_regime_ok"])
            self.assertEqual(r0["breakout_overlay"]["confirmed_fills_count"], 0)

            # 3) Next 4h bar (+4h): BTC reclaims 20d EMA -> Sleeve A skips idempotently, Sleeve B opens DEMON01USDT!
            t_plus_4h = self.now + datetime.timedelta(hours=4)
            d1, bo1_bull = _make_daily_and_4h(t_plus_4h, btc_bull=True)
            r1 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=91.0,
                snapshot=d1,
                breakout_snapshot=bo1_bull,
                now_utc=t_plus_4h,
            )
            self.assertEqual(r1["event"], "rebalance_skipped_idempotent")
            self.assertTrue(r1["breakout_overlay"]["btc_regime_ok"])
            self.assertEqual(r1["breakout_overlay"]["confirmed_fills_count"], 1)
            self.assertEqual(r1["breakout_overlay"]["active_breakout_positions"], ["DEMON01USDT"])

            # 4) Day +7 weekly Sleeve A rebalance: MUST preserve active DEMON01USDT breakout runner untouched!
            t_plus_7d = self.now + datetime.timedelta(days=7)
            d7, bo7_bull = _make_daily_and_4h(t_plus_7d, btc_bull=True)
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_before_w2 = RuntimeState.from_dict(json.load(f))
            demon_qty_before = st_before_w2.positions["DEMON01USDT"].qty
            self.assertGreater(demon_qty_before, 0.0)

            r7 = run_rebalance_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=91.0,
                snapshot=d7,
                breakout_snapshot=bo7_bull,
                now_utc=t_plus_7d,
            )
            self.assertEqual(r7["event"], "rebalance_executed")
            # Zero Sleeve A rebalance orders touched DEMON01USDT!
            rebal_syms = {f["symbol"] for f in r7["fills"]}
            self.assertNotIn("DEMON01USDT", rebal_syms)
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_after_w2 = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st_after_w2.positions["DEMON01USDT"].qty, demon_qty_before, places=8)
            self.assertIn("DEMON01USDT", st_after_w2.breakout_positions)

            # 5) DEMON01USDT rallies from $2.00 to $3.00 (+50%), then drops -22% to $2.34 -> monitor triggers
            #    trailing_stop_20pct, closes DEMON01USDT, and sets 24h cooldown!
            t_mon = t_plus_7d + datetime.timedelta(hours=2)
            bbo_trail = {**d7.live_bbo, "DEMON01USDT": (2.339, 2.341)}
            bars_1h = {"DEMON01USDT": ((int((t_plus_7d + datetime.timedelta(hours=1)).timestamp() * 1000), 3.00, 2.60),)}
            rec_mon = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo=bbo_trail,
                instruments=d7.instruments,
                now_utc=t_mon,
                funding_rates_since_last={s: 0.0 for s in st_after_w2.positions},
                closed_1h_bars_by_sym=bars_1h,
            )
            self.assertEqual(rec_mon["action"], "single_coin_stop")
            self.assertEqual(rec_mon["triggered_symbols"], ["DEMON01USDT"])
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st_closed = RuntimeState.from_dict(json.load(f))
            self.assertNotIn("DEMON01USDT", st_closed.breakout_positions)
            self.assertIn("DEMON01USDT", st_closed.breakout_cooldown_until_ms)
            self.assertGreater(
                st_closed.breakout_cooldown_until_ms["DEMON01USDT"],
                int(t_mon.timestamp() * 1000) + 23 * ONE_H_MS,
            )

        # 6) Regression for all 5 Codex review findings on dual-sleeve:
        #    (a) 4h OI aligns snapshot B + FOUR_H_MS to bar B (no 4h lag);
        #    (b) 1h kline HTTP failure returns None and does NOT advance last_peak_check_ms cursor;
        #    (c) Live mark 149 does NOT retroactively poison historical 1h bars (105, 100) -> (150, 145);
        #    (d) Intraday DD >= 7% blocks new 4h breakout entries fail-closed;
        #    (e) Crash after 1st breakout fill recovers BreakoutPositionState from pending_breakout_entries on monitor.
        from python.xs_multi_alpha import market_data as md_mod
        from python.xs_multi_alpha.risk import BreakoutPositionState
        from python.xs_multi_alpha.runner import _reconcile_breakout_positions_with_holdings

        # (a) 4h OI close alignment
        b_last = compute_last_closed_4h_bar_open_ms(self.now)
        b_grid = (b_last - FOUR_H_MS, b_last)
        seen_4h_oi_urls: list[str] = []

        def fake_4h_get(url: str, timeout_sec: float = 15.0, retries: int = 3) -> object:
            if "/v5/market/kline" in url and "interval=240" in url:
                return {"retCode": 0, "result": {"list": [[str(t), "1", "2", "1", "1.5", "10", "5000000"] for t in b_grid]}}
            if "/v5/market/open-interest" in url:
                seen_4h_oi_urls.append(url)
                return {
                    "retCode": 0,
                    "result": {
                        "list": [
                            {"timestamp": str(b_grid[0] + FOUR_H_MS), "openInterest": "777"},
                            {"timestamp": str(b_grid[1] + FOUR_H_MS), "openInterest": "888"},
                        ]
                    },
                }
            if "/v5/market/premium-index-price-kline" in url:
                return {"retCode": 0, "result": {"list": [[str(t), "0", "0", "0", "-0.0002"] for t in b_grid]}}
            if "/v5/market/kline" in url and "interval=60" in url:
                return None  # simulate HTTP timeout
            raise AssertionError(url)

        with mock.patch.object(md_mod, "_http_get_json", side_effect=fake_4h_get):
            _, bs_test = md_mod._fetch_one_4h_overlay_series("DEMON01USDT", b_grid, True)
            self.assertIn(f"endTime={b_last + FOUR_H_MS}", seen_4h_oi_urls[0])
            self.assertEqual(bs_test.oi_contracts, (777.0, 888.0))
            # (b) 1h fetch failure returns None (not empty tuple)
            self.assertIsNone(md_mod.fetch_closed_1h_bars_since("DEMON01USDT", b_last - 2 * ONE_H_MS, now_utc=self.now))

        # (c) Non-retroactive peak reconciliation & monotonic intra-hour pump safety:
        #     peak=100, sl=90, single 1h pump bar (high=150, low=100), live mark=149 -> NO false stop, peak=150;
        #     subsequent 1h pullback bar (high=148, low=119 <= 120) -> triggers trailing_stop_20pct!
        st_nr = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=prof.value,
            equity_usd=100.0,
            peak_equity_usd=100.0,
            day_peak_equity_usd=100.0,
            positions={"RUNNERUSDT": PositionState("RUNNERUSDT", "RUNNERUSDT", 0.20, 100.0, 100.0, 149.0)},
            breakout_positions={
                "RUNNERUSDT": BreakoutPositionState(
                    symbol="RUNNERUSDT",
                    bybit_symbol="RUNNERUSDT",
                    qty=0.20,
                    entry_price=100.0,
                    peak_price=100.0,
                    sl_price=90.0,
                    opened_at_ms=1000,
                    deadline_ms=999_999_999_999,
                    last_peak_check_ms=2000,
                )
            },
        )
        _reconcile_breakout_positions_with_holdings(st_nr, 5000, 24)
        self.assertAlmostEqual(st_nr.breakout_positions["RUNNERUSDT"].peak_price, 100.0)
        g_ds = RiskGuard(ExecutionMode.SHADOW, prof)
        dec_nr = g_ds.evaluate_intraday_risk(
            st_nr,
            {"RUNNERUSDT": (148.95, 149.05)},
            now_ms=5000,
            closed_1h_bars_by_sym={"RUNNERUSDT": ((2000, 105.0, 100.0), (3000, 150.0, 100.0))},
        )
        self.assertEqual(dec_nr.action, "ok")
        self.assertAlmostEqual(st_nr.breakout_positions["RUNNERUSDT"].peak_price, 150.0)
        dec_nr_pullback = g_ds.evaluate_intraday_risk(
            st_nr,
            {"RUNNERUSDT": (124.95, 125.05)},
            now_ms=6000,
            closed_1h_bars_by_sym={"RUNNERUSDT": ((4000, 148.0, 119.0),)},
        )
        self.assertEqual(dec_nr_pullback.action, "single_coin_stop")
        self.assertEqual(dec_nr_pullback.triggered_symbols, ("RUNNERUSDT",))

        # (d) Intraday DD >= 7% blocks breakout scan from adding exposure;
        # (e) Pending breakout entry promotes into breakout_positions upon monitor reconciliation!
        with tempfile.TemporaryDirectory() as td_rec:
            d_dd, bo_dd = _make_daily_and_4h(self.now, btc_bull=True)
            st_dd = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=100.0,
                peak_equity_usd=110.0,
                day_peak_equity_usd=110.0,  # 9.09% intraday DD >= 7% halve threshold!
                last_rebalance_day_utc=datetime.datetime.fromtimestamp(
                    d_dd.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
                ).strftime("%Y-%m-%d"),
                daily_refs_day_utc=datetime.datetime.fromtimestamp(
                    d_dd.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
                ).strftime("%Y-%m-%d"),
                positions={"DU001USDT": PositionState("DU001USDT", "DU001USDT", 1.0, 1.1, 1.1, 1.1)},
                pending_breakout_entries={
                    "RECOVUSDT": BreakoutPositionState(
                        symbol="RECOVUSDT",
                        bybit_symbol="RECOVUSDT",
                        qty=10.0,
                        entry_price=2.0,
                        peak_price=2.0,
                        sl_price=1.8,
                        opened_at_ms=1000,
                        deadline_ms=999_999_999_999,
                    )
                },
            )
            st_dd.positions["RECOVUSDT"] = PositionState("RECOVUSDT", "RECOVUSDT", 10.0, 2.0, 2.0, 2.0)
            with open(os.path.join(td_rec, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_dd.to_dict(), f)
            r_blocked = run_rebalance_cycle(
                state_dir=td_rec,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=100.0,
                snapshot=d_dd,
                breakout_snapshot=bo_dd,
                now_utc=self.now,
            )
            self.assertNotIn("breakout_overlay", r_blocked)
            with open(os.path.join(td_rec, "state.json"), "r", encoding="utf-8") as f:
                st_after_dd = RuntimeState.from_dict(json.load(f))
            # RECOVUSDT was promoted from pending_breakout_entries into breakout_positions, and DEMON01USDT was NOT opened!
            self.assertIn("RECOVUSDT", st_after_dd.breakout_positions)
            self.assertEqual(len(st_after_dd.pending_breakout_entries), 0)
            self.assertNotIn("DEMON01USDT", st_after_dd.positions)

        # (f) Same-day stopped_symbols_today CANNOT reopen via 4h breakout overlay on the same UTC trading day!
        with tempfile.TemporaryDirectory() as td_stop:
            d_st, bo_st = _make_daily_and_4h(self.now, btc_bull=True)
            day_str_st = datetime.datetime.fromtimestamp(
                d_st.last_closed_day_ms / 1000.0, tz=datetime.timezone.utc
            ).strftime("%Y-%m-%d")
            st_stop = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=100.0,
                peak_equity_usd=100.0,
                day_peak_equity_usd=100.0,
                last_rebalance_day_utc=day_str_st,
                daily_refs_day_utc=day_str_st,
                stopped_symbols_today=["DEMON01USDT"],
                positions={},
            )
            with open(os.path.join(td_stop, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_stop.to_dict(), f)
            r_stop_bo = run_rebalance_cycle(
                state_dir=td_stop,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=100.0,
                snapshot=d_st,
                breakout_snapshot=bo_st,
                now_utc=self.now,
            )
            self.assertEqual(r_stop_bo["breakout_overlay"]["confirmed_fills_count"], 0)
            with open(os.path.join(td_stop, "state.json"), "r", encoding="utf-8") as f:
                st_after_stop = RuntimeState.from_dict(json.load(f))
            self.assertNotIn("DEMON01USDT", st_after_stop.positions)

        # (g) Mid-epoch breakout position settles Shadow funding ONLY from its actual opened_at_ms (12:05 UTC),
        #     while Sleeve A position settles from epoch start (00:05 UTC)!
        from python.xs_multi_alpha.runner import _settle_shadow_funding_and_mtm

        day0_ms = compute_last_closed_utc_day_ms(self.now)
        epoch_0005_ms = day0_ms + 5 * 60 * 1000
        bo_1205_ms = day0_ms + (12 * 60 + 5) * 60 * 1000
        ds_1pct_bo = DailySeries(
            symbol="DEMON01USDT",
            day_ts_ms=(day0_ms,),
            high=(2.38,),
            close=(2.38,),
            oi_contracts=(1_000_000.0,),
            fr_bybit_daily=(0.01,),  # +1%/day funding
            fr_binance_daily=(float("nan"),),
            turnover_usd=(5_000_000.0,),
            premium_daily=(0.0,),
        )
        ds_1pct_a = DailySeries(
            symbol="DU001USDT",
            day_ts_ms=(day0_ms,),
            high=(1.0,),
            close=(1.0,),
            oi_contracts=(1_000_000.0,),
            fr_bybit_daily=(0.01,),  # +1%/day funding
            fr_binance_daily=(float("nan"),),
            turnover_usd=(5_000_000.0,),
            premium_daily=(0.0,),
        )
        snap_fund = LiveMarketSnapshot(
            fetched_at_utc=self.now + datetime.timedelta(days=1),
            last_closed_day_ms=day0_ms,
            series_by_symbol={"DEMON01USDT": ds_1pct_bo, "DU001USDT": ds_1pct_a},
            live_bbo={"DEMON01USDT": (2.379, 2.381), "DU001USDT": (0.999, 1.001)},
            instruments={},
            recent_funding_24h={},
        )
        st_fund = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=prof.value,
            equity_usd=200.0,
            peak_equity_usd=200.0,
            day_peak_equity_usd=200.0,
            funding_epoch_start_ms=epoch_0005_ms,
            last_funding_settled_ms=epoch_0005_ms,
            positions={
                # Sleeve A long $100 opened at 00:05 UTC -> pays 100 * 0.01 * (23h55m / 24h) = $0.996528
                "DU001USDT": PositionState("DU001USDT", "DU001USDT", 100.0, 1.0, 1.0, 1.0),
                # Sleeve B long $47.60 (20 * $2.38) opened at 12:05 UTC -> pays 47.6 * 0.01 * (11h55m / 24h) = $0.236347
                "DEMON01USDT": PositionState("DEMON01USDT", "DEMON01USDT", 20.0, 2.38, 2.38, 2.38),
            },
            breakout_positions={
                "DEMON01USDT": BreakoutPositionState(
                    symbol="DEMON01USDT",
                    bybit_symbol="DEMON01USDT",
                    qty=20.0,
                    entry_price=2.38,
                    peak_price=2.38,
                    sl_price=2.142,
                    opened_at_ms=bo_1205_ms,
                    deadline_ms=bo_1205_ms + 168 * ONE_H_MS,
                )
            },
        )
        _settle_shadow_funding_and_mtm(
            st_fund, snap_fund, self.now + datetime.timedelta(days=1), online_mode=False
        )
        expected_a_fund = -100.0 * 0.01 * ((86400 - 300) / 86400.0)
        expected_bo_fund = -47.6 * 0.01 * ((86400 - 43500) / 86400.0)
        self.assertAlmostEqual(expected_bo_fund, -0.236347, places=5)
        self.assertAlmostEqual(st_fund.cumulative_funding_usd, expected_a_fund + expected_bo_fund, places=6)

        # (h) 1h closed bar low <= SL latches pending_exit_reason even when live BBO is missing at 09:01,
        #     so 09:02 rebound to 105 still executes the latched hard_sl_10pct exit!
        with tempfile.TemporaryDirectory() as td_nobbo:
            st_nb = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=100.0,
                peak_equity_usd=100.0,
                day_peak_equity_usd=100.0,
                positions={"RUNNERUSDT": PositionState("RUNNERUSDT", "RUNNERUSDT", 0.20, 100.0, 100.0, 100.0)},
                breakout_positions={
                    "RUNNERUSDT": BreakoutPositionState(
                        symbol="RUNNERUSDT",
                        bybit_symbol="RUNNERUSDT",
                        qty=0.20,
                        entry_price=100.0,
                        peak_price=100.0,
                        sl_price=90.0,
                        opened_at_ms=1000,
                        deadline_ms=int(self.now.timestamp() * 1000) + 168 * ONE_H_MS,
                        last_peak_check_ms=2000,
                    )
                },
            )
            with open(os.path.join(td_nobbo, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_nb.to_dict(), f)
            m_nobbo = run_monitor_cycle(
                state_dir=td_nobbo,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={},
                now_utc=self.now,
                funding_rates_since_last={"RUNNERUSDT": 0.0},
                closed_1h_bars_by_sym={"RUNNERUSDT": ((2000, 101.0, 85.0),)},
            )
            self.assertEqual(m_nobbo["action"], "single_coin_stop")
            self.assertEqual(m_nobbo["missing_bbo_symbols"], ["RUNNERUSDT"])
            with open(os.path.join(td_nobbo, "state.json"), "r", encoding="utf-8") as f:
                st_latched = RuntimeState.from_dict(json.load(f))
            self.assertEqual(st_latched.breakout_positions["RUNNERUSDT"].pending_exit_reason, "hard_sl_10pct")
            # Next tick at 09:02: price bounced to 105 and no new 1h bar -> latched exit still closes RUNNERUSDT!
            m_rebound = run_monitor_cycle(
                state_dir=td_nobbo,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"RUNNERUSDT": (104.95, 105.05)},
                now_utc=self.now + datetime.timedelta(minutes=1),
                funding_rates_since_last={"RUNNERUSDT": 0.0},
                closed_1h_bars_by_sym={},
            )
            self.assertEqual(m_rebound["action"], "single_coin_stop")
            self.assertEqual(m_rebound["confirmed_fills_count"], 1)
            with open(os.path.join(td_nobbo, "state.json"), "r", encoding="utf-8") as f:
                st_closed_nb = RuntimeState.from_dict(json.load(f))
            self.assertNotIn("RUNNERUSDT", st_closed_nb.breakout_positions)

        # (i) Repeated evaluate_intraday_risk with the same 1h bars (as during LiveSmall post-cancel re-check
        #     when sibling B triggers a hard stop) is idempotent and does NOT retroactively stop coin A!
        st_idem = RuntimeState(
            mode=ExecutionMode.LIVE_SMALL.value,
            profile=prof.value,
            equity_usd=200.0,
            peak_equity_usd=200.0,
            day_peak_equity_usd=200.0,
            positions={
                "AUSDT": PositionState("AUSDT", "AUSDT", 0.20, 100.0, 100.0, 149.0),
                "BUSDT": PositionState("BUSDT", "BUSDT", 0.20, 100.0, 100.0, 88.0),
            },
            breakout_positions={
                "AUSDT": BreakoutPositionState(
                    symbol="AUSDT",
                    bybit_symbol="AUSDT",
                    qty=0.20,
                    entry_price=100.0,
                    peak_price=100.0,
                    sl_price=90.0,
                    opened_at_ms=1000,
                    deadline_ms=999_999_999_999,
                    last_peak_check_ms=2000,
                ),
                "BUSDT": BreakoutPositionState(
                    symbol="BUSDT",
                    bybit_symbol="BUSDT",
                    qty=0.20,
                    entry_price=100.0,
                    peak_price=100.0,
                    sl_price=90.0,
                    opened_at_ms=1000,
                    deadline_ms=999_999_999_999,
                    last_peak_check_ms=2000,
                ),
            },
        )
        same_bars = {
            "AUSDT": ((3000, 150.0, 100.0),),
            "BUSDT": ((3000, 101.0, 88.0),),
        }
        same_bbo = {"AUSDT": (148.95, 149.05), "BUSDT": (87.95, 88.05)}
        d_pass1 = g_ds.evaluate_intraday_risk(st_idem, same_bbo, now_ms=5000, closed_1h_bars_by_sym=same_bars)
        self.assertEqual(d_pass1.action, "single_coin_stop")
        self.assertEqual(d_pass1.triggered_symbols, ("BUSDT",))
        self.assertAlmostEqual(st_idem.breakout_positions["AUSDT"].peak_price, 150.0)
        self.assertIsNone(st_idem.breakout_positions["AUSDT"].pending_exit_reason)
        # Pass 2 (identical eff_1h_bars after cancel_all_open_orders + position sync): AUSDT MUST remain unstopped!
        d_pass2 = g_ds.evaluate_intraday_risk(st_idem, same_bbo, now_ms=5000, closed_1h_bars_by_sym=same_bars)
        self.assertEqual(d_pass2.action, "single_coin_stop")
        self.assertEqual(d_pass2.triggered_symbols, ("BUSDT",))
        self.assertIsNone(st_idem.breakout_positions["AUSDT"].pending_exit_reason)

        # (j) Two-tick live vs historical peak isolation:
        #     08:59 monitor sees live=149 (no closed 08:00 bar yet -> peak_price=149, bar_peak_price stays 100);
        #     09:01 monitor evaluates closed 08:00 bar (high=150, low=100) with live=149 -> NO false stop!
        with tempfile.TemporaryDirectory() as td_2tick:
            st_2t = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=100.0,
                peak_equity_usd=100.0,
                day_peak_equity_usd=100.0,
                positions={"PUMPUSDT": PositionState("PUMPUSDT", "PUMPUSDT", 0.20, 100.0, 100.0, 100.0)},
                breakout_positions={
                    "PUMPUSDT": BreakoutPositionState(
                        symbol="PUMPUSDT",
                        bybit_symbol="PUMPUSDT",
                        qty=0.20,
                        entry_price=100.0,
                        peak_price=100.0,
                        sl_price=90.0,
                        opened_at_ms=1000,
                        deadline_ms=int(self.now.timestamp() * 1000) + 168 * ONE_H_MS,
                        last_peak_check_ms=2000,
                    )
                },
            )
            with open(os.path.join(td_2tick, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_2t.to_dict(), f)
            # Tick 1 (08:59): live_mid=149, no closed 1h bar yet
            m_0859 = run_monitor_cycle(
                state_dir=td_2tick,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"PUMPUSDT": (148.95, 149.05)},
                now_utc=self.now,
                funding_rates_since_last={"PUMPUSDT": 0.0},
                closed_1h_bars_by_sym={},
            )
            self.assertEqual(m_0859["action"], "ok")
            with open(os.path.join(td_2tick, "state.json"), "r", encoding="utf-8") as f:
                st_after_0859 = RuntimeState.from_dict(json.load(f))
            self.assertAlmostEqual(st_after_0859.breakout_positions["PUMPUSDT"].peak_price, 149.0)
            self.assertAlmostEqual(st_after_0859.breakout_positions["PUMPUSDT"].bar_peak_price, 100.0)
            # Tick 2 (09:01): closed 08:00 bar (high=150, low=100) arrives while live_mid=149 -> MUST stay open!
            m_0901 = run_monitor_cycle(
                state_dir=td_2tick,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={"PUMPUSDT": (148.95, 149.05)},
                now_utc=self.now + datetime.timedelta(minutes=2),
                funding_rates_since_last={"PUMPUSDT": 0.0},
                closed_1h_bars_by_sym={"PUMPUSDT": ((2000, 150.0, 100.0),)},
            )
            self.assertEqual(m_0901["action"], "ok")
            with open(os.path.join(td_2tick, "state.json"), "r", encoding="utf-8") as f:
                st_after_0901 = RuntimeState.from_dict(json.load(f))
            self.assertIn("PUMPUSDT", st_after_0901.breakout_positions)
            self.assertAlmostEqual(st_after_0901.breakout_positions["PUMPUSDT"].peak_price, 150.0)
            self.assertAlmostEqual(st_after_0901.breakout_positions["PUMPUSDT"].bar_peak_price, 150.0)

    def test_dual_sleeve_micro_100_sleeve_a_hardening_gates_vol_penalty_and_long_stop(self) -> None:
        # 1) All 8 pre-existing StrategyProfile spec_sha256 hashes MUST remain byte-identical!
        expected_existing_hashes = {
            StrategyProfile.MAIN_A_SIGNALNET_3F: "a3f17fdaabb927dbdadff08904cb13b997e431212a7cbb5734555cc2b3f2e49a",
            StrategyProfile.MAIN_B_ALLWEATHER_4F: "b315d6afa424cba641a71b78831e012adefbcfa5357935b3247adff0e4c554f6",
            StrategyProfile.MAIN_B_MICRO_10C: "003d29943f485dd3eb242ae47226417e19e32c0f98d45c987b0cdd326d057253",
            StrategyProfile.MAIN_B_MICRO_10C_3X: "f809bfb31e3186baba8fb6a6a0e18c8e8edb16d76716bd97296b1ef05c449a91",
            StrategyProfile.SOLO_CARRY7D: "0d6b7788d25c55d450cd2602b0f570b3cc9820e82100a1fd3c6f02928365583b",
            StrategyProfile.FULL_MARKET_OI_MOM_V1: "0c640b19f32d6d87631d8532d95b72e08fbd7cf9e4abec67aef7042c0d7042cc",
            StrategyProfile.FULL_MARKET_OI_MOM_MICRO_100: "8a5792bcc3496c4aafaa19952a0680355ac8232715afeaea6bdd0227f5ca19d6",
            StrategyProfile.FULL_MARKET_DUAL_SLEEVE_V1: "aaffcde237c26796d3332fd0ca79a1834a9a63bce165c08acb4ce520865984b4",
        }
        for p_existing, h_expected in expected_existing_hashes.items():
            self.assertEqual(spec_sha256(p_existing), h_expected, f"unexpected hash drift for {p_existing.value}")

        prof = StrategyProfile.FULL_MARKET_DUAL_SLEEVE_MICRO_100
        self.assertNotEqual(
            spec_sha256(prof),
            "f7165c9d591a83f8a8125b879cf675a19a0ffe9a999a2ee81fe15de57a3229d6",
        )

        # 2) Build 48-symbol universe containing 3 classic traps that hurt un-gated micro_100:
        #    - DISTRIBUSDT (r30=+400%, but r7=-30%, oi7=-18% -> distributing blow-off top like FIGHTUSDT)
        #    - CROWDUSDT   (r30=+180%, r7=+15%, oi7=+10%, but prem=+9bp, fr24=+12bp -> crowded perp top like POWERUSDT)
        #    - WILDVOLUSDT (r30=+90%, r7=+12%, oi7=+10%, prem=0, fr24=+2bp, but 28%/day wild swings -> penalized by -z_vol14)
        n_days = 36
        last_day = compute_last_closed_utc_day_ms(self.now)
        day_grid = tuple(last_day - (n_days - 1 - i) * 86_400_000 for i in range(n_days))
        series: Dict[str, DailySeries] = {}

        for idx in range(45):
            sym = f"CLEAN{idx:02d}USDT"
            px = 1.0
            closes, highs, ois, prems, frs = [], [], [], [], []
            drift = (idx - 22.0) * 0.0012
            for d in range(n_days):
                px = max(0.1, px * (1.0 + drift + 0.008 * math.sin(0.6 * d + idx)))
                closes.append(px)
                highs.append(px * 1.01)
                ois.append(5_000_000.0 * (1.0 + (0.08 if idx >= 35 and d >= n_days - 7 else 0.0)))
                prems.append(0.0001 if idx >= 25 else -0.0002)  # <= +1bp
                frs.append(0.0002 if idx >= 25 else -0.0001)  # <= +2bp
            series[sym] = DailySeries(
                symbol=sym,
                day_ts_ms=day_grid,
                high=tuple(highs),
                close=tuple(closes),
                oi_contracts=tuple(ois),
                fr_bybit_daily=tuple(frs),
                fr_binance_daily=tuple(float("nan") for _ in range(n_days)),
                turnover_usd=tuple(10_000_000.0 for _ in range(n_days)),
                premium_daily=tuple(prems),
            )

        # Trap 1: DISTRIBUSDT (+400% over first 28d, then -30% over last 7d & OI -18%)
        dist_c = [1.0 * (1.06 ** min(d, 28)) for d in range(n_days)]
        for d in range(n_days - 7, n_days):
            dist_c[d] = dist_c[n_days - 8] * (0.70 ** ((d - (n_days - 8)) / 7.0))
        dist_oi = [6_000_000.0] * (n_days - 7) + [4_900_000.0] * 7
        series["DISTRIBUSDT"] = DailySeries(
            symbol="DISTRIBUSDT",
            day_ts_ms=day_grid,
            high=tuple(c * 1.02 for c in dist_c),
            close=tuple(dist_c),
            oi_contracts=tuple(dist_oi),
            fr_bybit_daily=tuple(0.0002 for _ in range(n_days)),
            fr_binance_daily=tuple(float("nan") for _ in range(n_days)),
            turnover_usd=tuple(12_000_000.0 for _ in range(n_days)),
            premium_daily=tuple(0.0001 for _ in range(n_days)),
        )

        # Trap 2: CROWDUSDT (+180% r30, +15% r7, but prem=+9bp > +5bp and fr24=+12bp > +5bp)
        crowd_c = [1.0 * (1.03 ** d) for d in range(n_days)]
        series["CROWDUSDT"] = DailySeries(
            symbol="CROWDUSDT",
            day_ts_ms=day_grid,
            high=tuple(c * 1.02 for c in crowd_c),
            close=tuple(crowd_c),
            oi_contracts=tuple(5_000_000.0 * (1.005 ** d) for d in range(n_days)),
            fr_bybit_daily=tuple(0.0012 for _ in range(n_days)),
            fr_binance_daily=tuple(float("nan") for _ in range(n_days)),
            turnover_usd=tuple(12_000_000.0 for _ in range(n_days)),
            premium_daily=tuple(0.0009 for _ in range(n_days)),
        )

        # Trap 3: WILDVOLUSDT (huge +/-26% daily oscillation so vol14 is extreme)
        wild_c = []
        p_w = 1.0
        for d in range(n_days):
            p_w *= 1.28 if d % 2 == 0 else 0.80
            wild_c.append(p_w)
        wild_c[-1] = wild_c[-8] * 1.15
        series["WILDVOLUSDT"] = DailySeries(
            symbol="WILDVOLUSDT",
            day_ts_ms=day_grid,
            high=tuple(c * 1.05 for c in wild_c),
            close=tuple(wild_c),
            oi_contracts=tuple(5_000_000.0 * (1.004 ** d) for d in range(n_days)),
            fr_bybit_daily=tuple(0.0002 for _ in range(n_days)),
            fr_binance_daily=tuple(float("nan") for _ in range(n_days)),
            turnover_usd=tuple(12_000_000.0 for _ in range(n_days)),
            premium_daily=tuple(0.0001 for _ in range(n_days)),
        )

        res = compute_target_weights(series, prof, apply_deadband=False)
        chosen_longs = {s for s, w in res.target_weights.items() if w > 0.0}
        chosen_shorts = {s for s, w in res.target_weights.items() if w < 0.0}
        self.assertEqual(len(chosen_longs), 5)
        self.assertEqual(len(chosen_shorts), 5)
        self.assertNotIn("DISTRIBUSDT", chosen_longs)
        self.assertNotIn("CROWDUSDT", chosen_longs)
        self.assertNotIn("WILDVOLUSDT", chosen_longs)

        # Frozen sibling profiles (where long_r7_floor is None) keep universe eligibility even if close[-8] is NaN!
        s40 = {f"CLEAN{i:02d}USDT": series[f"CLEAN{i:02d}USDT"] for i in range(40)}
        c0 = list(s40["CLEAN00USDT"].close)
        c0[-8] = float("nan")
        s40["CLEAN00USDT"] = DailySeries(
            symbol="CLEAN00USDT",
            day_ts_ms=s40["CLEAN00USDT"].day_ts_ms,
            high=s40["CLEAN00USDT"].high,
            close=tuple(c0),
            oi_contracts=s40["CLEAN00USDT"].oi_contracts,
            fr_bybit_daily=s40["CLEAN00USDT"].fr_bybit_daily,
            fr_binance_daily=s40["CLEAN00USDT"].fr_binance_daily,
            turnover_usd=s40["CLEAN00USDT"].turnover_usd,
            premium_daily=s40["CLEAN00USDT"].premium_daily,
        )
        res_v1_nan = compute_target_weights(s40, StrategyProfile.FULL_MARKET_OI_MOM_V1, apply_deadband=False)
        self.assertEqual(res_v1_nan.valid_symbol_count, 40)

        # 3) Sleeve A -12% intraday long hard stop fires on Sleeve A longs (-12.5% from day_ref_price),
        #    while Sleeve B breakout runners (in breakout_positions) use -20% peak trail and are NOT cut at -13%!
        from python.xs_multi_alpha.risk import BreakoutPositionState

        g = RiskGuard(ExecutionMode.SHADOW, prof)
        st = RuntimeState(
            mode=ExecutionMode.SHADOW.value,
            profile=prof.value,
            equity_usd=100.0,
            peak_equity_usd=100.0,
            day_peak_equity_usd=100.0,
            positions={
                # Sleeve A long ($10 notional) drops -12.5% intraday (100 -> 87.5) -> MUST stop!
                "SLEEVEA_L": PositionState("SLEEVEA_L", "SLEEVEA_L", 0.10, 100.0, 100.0, 100.0),
                # Sleeve B breakout runner ($20 notional) rallied 100 -> 180 and pulled back -13.3% intraday to 156
                # (156 > 180 * 0.80 = 144 trailing stop) -> MUST NOT be choked by Sleeve A -12% stop!
                "SLEEVEB_L": PositionState("SLEEVEB_L", "SLEEVEB_L", 0.11, 100.0, 180.0, 180.0),
                # Sleeve A short ($10 notional) adverse +15% (< +35% short stop) -> MUST NOT stop!
                "SLEEVEA_S": PositionState("SLEEVEA_S", "SLEEVEA_S", -0.10, 100.0, 100.0, 100.0),
            },
            breakout_positions={
                "SLEEVEB_L": BreakoutPositionState(
                    symbol="SLEEVEB_L",
                    bybit_symbol="SLEEVEB_L",
                    qty=0.11,
                    entry_price=100.0,
                    peak_price=180.0,
                    bar_peak_price=180.0,
                    sl_price=90.0,
                    opened_at_ms=1000,
                    deadline_ms=int(self.now.timestamp() * 1000) + 168 * 3_600_000,
                )
            },
        )
        dec = g.evaluate_intraday_risk(
            st,
            {
                "SLEEVEA_L": (87.45, 87.55),
                "SLEEVEB_L": (155.95, 156.05),
                "SLEEVEA_S": (114.95, 115.05),
            },
            now_ms=int(self.now.timestamp() * 1000),
        )
        self.assertEqual(dec.action, "single_coin_stop")
        self.assertEqual(dec.triggered_symbols, ("SLEEVEA_L",))

        # 4) Same-day rebalance (e.g. phase-2 reduce-first or --force-same-day rotation after a coin stop)
        #    automatically skips stopped_symbols_today and promotes the next eligible candidate cleanly!
        top1_long = sorted(chosen_longs)[0]
        res_skip_stopped = compute_target_weights(
            series, prof, apply_deadband=False, banned_symbols=[top1_long]
        )
        new_longs = {s for s, w in res_skip_stopped.target_weights.items() if w > 0.0}
        new_shorts = {s for s, w in res_skip_stopped.target_weights.items() if w < 0.0}
        self.assertEqual(len(new_longs), 5)
        self.assertEqual(len(new_shorts), 5)
        self.assertNotIn(top1_long, new_longs)
        self.assertEqual(res_skip_stopped.valid_symbol_count, res.valid_symbol_count)

        with tempfile.TemporaryDirectory() as td_f:
            bbo_f = {s: (ds.close[-1] * 0.9995, ds.close[-1] * 1.0005) for s, ds in series.items()}
            insts_f = {
                s: InstrumentMeta(s, s, "Trading", "0.01", 0.01, 5.0, "0.0001")
                for s in series
            }
            snap_f = LiveMarketSnapshot(
                fetched_at_utc=self.now,
                last_closed_day_ms=last_day,
                series_by_symbol=series,
                live_bbo=bbo_f,
                instruments=insts_f,
                recent_funding_24h={s: ds.fr_bybit_daily[-1] for s, ds in series.items()},
            )
            day_str_f = datetime.datetime.fromtimestamp(
                last_day / 1000.0, tz=datetime.timezone.utc
            ).strftime("%Y-%m-%d")
            st_f = RuntimeState(
                mode=ExecutionMode.SHADOW.value,
                profile=prof.value,
                equity_usd=100.0,
                peak_equity_usd=100.0,
                day_peak_equity_usd=100.0,
                last_rebalance_day_utc=day_str_f,
                daily_refs_day_utc=day_str_f,
                stopped_symbols_today=[top1_long],
            )
            with open(os.path.join(td_f, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_f.to_dict(), f)
            rec_f = run_rebalance_cycle(
                state_dir=td_f,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=100.0,
                snapshot=snap_f,
                force_same_day=True,
                now_utc=self.now,
            )
            self.assertEqual(rec_f["event"], "rebalance_executed")
            with open(os.path.join(td_f, "state.json"), "r", encoding="utf-8") as f:
                st_post_f = RuntimeState.from_dict(json.load(f))
            self.assertNotIn(top1_long, st_post_f.positions)
            self.assertEqual(sum(1 for p in st_post_f.positions.values() if p.qty > 0), 5)
            self.assertEqual(sum(1 for p in st_post_f.positions.values() if p.qty < 0), 5)


if __name__ == "__main__":
    unittest.main()
