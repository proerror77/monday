"""Comprehensive unit tests for Deep Wick LiveSmall runtime, envelope, strategy, WS, and reconciliation."""

from __future__ import annotations

import asyncio
import datetime
import json
import os
import tempfile
import unittest
from unittest import mock
from pathlib import Path
from typing import Dict, List, Optional, Tuple

import python.deep_wick_live.bybit_v5 as bybit_v5_mod
from python.deep_wick_live.bybit_v5 import (
    DEFAULT_RECV_WINDOW_MS,
    ENTRY_LINK_PREFIX,
    TP_LINK_PREFIX,
    BybitV5PrivateClient,
    BybitV5PublicClient,
)
from python.deep_wick_live.envelope import (
    EnvelopeError,
    LiveSmallEnvelope,
    load_envelope,
    main as envelope_cli_main,
    save_envelope,
    sign_envelope,
    verify_envelope,
)
from python.deep_wick_live.runner import DeepWickRunner, _acquire_state_lock, run_flatten
from python.deep_wick_live.spec import (
    CANONICAL_UNIVERSE_36,
    MARKET_REF_SYMBOL,
    ExecutionMode,
    StrategyProfile,
    spec_for_profile,
    spec_sha256,
)
from python.deep_wick_live.strategy import (
    ArmedEntryOrder,
    Bar1m,
    DeepWickEngine,
    InstrumentMeta,
    RuntimeState,
    append_jsonl,
    atomic_write_json,
    format_quantized,
    quantize_down,
    quantize_up,
)
from python.deep_wick_live.ws_client import AsyncWebSocketClient, WebSocketError, rfc6455_accept_key

TEST_HMAC = "unit-test-hmac-secret-deep-wick-2026"


def _make_instruments(syms) -> Dict[str, InstrumentMeta]:
    return {
        s: InstrumentMeta(
            symbol=s,
            tick_size=0.001,
            qty_step=0.1,
            min_order_qty=0.1,
            min_notional_usd=5.0,
        )
        for s in syms
    }


def _seed_warmed_engine(
    profile: StrategyProfile = StrategyProfile.DEEP_WICK_180_MICRO,
    now_ms: int = 1_765_900_000_000,
) -> DeepWickEngine:
    spec = spec_for_profile(profile)
    all_syms = (spec.market_ref_symbol,) + spec.universe
    st = RuntimeState(
        profile=profile.value,
        mode=ExecutionMode.LIVE_SMALL.value,
        day_utc="2026-12-17",
        day_start_equity_usd=96.5,
        equity_usd=96.5,
        available_balance_usd=96.5,
        peak_equity_usd=96.5,
        ws_last_msg_ms=now_ms,
    )
    eng = DeepWickEngine(spec, st, _make_instruments(all_syms))
    base_min = ((now_ms // 60_000) - 70) * 60_000
    for s in all_syms:
        px = 100.0 if s == MARKET_REF_SYMBOL else 10.0
        for k in range(70):
            ts = base_min + k * 60_000
            eng.append_closed_bar(s, Bar1m(ts_ms=ts, open=px, high=px * 1.001, low=px * 0.999, close=px))
        eng.update_ticker(s, bid1=px * 0.9995, ask1=px * 1.0005, last_px=px, now_ms=now_ms)
    return eng


class _FakePublicClient(BybitV5PublicClient):
    def __init__(self, insts: Dict[str, InstrumentMeta], tickers: Dict[str, Tuple[float, float, float]]):
        self._insts = dict(insts)
        self._tickers = dict(tickers)

    def fetch_instruments_info(self, symbols):
        return {s: self._insts[s] for s in symbols if s in self._insts}

    def fetch_tickers(self, symbols):
        return {s: self._tickers[s] for s in symbols if s in self._tickers}

    def fetch_closed_1m_klines(self, symbol: str, now_ms: int, limit: int = 95):
        base_min = ((now_ms // 60_000) - 70) * 60_000
        px = 100.0 if symbol == MARKET_REF_SYMBOL else 10.0
        return [
            Bar1m(ts_ms=base_min + k * 60_000, open=px, high=px * 1.001, low=px * 0.999, close=px)
            for k in range(70)
        ]


class _FakePrivateClient:
    def __init__(self, equity: float = 96.5):
        self.equity = equity
        self.avail = equity
        self.positions: Dict[str, Tuple[float, float, float]] = {}
        self.open_orders: List[dict] = []
        self.order_statuses: Dict[str, Tuple[str, float, float]] = {}
        self.placed_post_only: List[dict] = []
        self.placed_ioc: List[dict] = []
        self.cancelled_ids: List[str] = []
        self.cancel_all_calls: List[bool] = []
        self._seq = 0

    def verify_account_and_envelope(self, *, allow_nav_above_cap: bool = False):
        return "226708813", self.equity, self.avail

    def fetch_wallet_equity(self):
        return self.equity, self.avail

    def fetch_open_positions(self):
        return dict(self.positions)

    def fetch_open_orders(self, symbol: Optional[str] = None):
        if symbol:
            return [o for o in self.open_orders if o["symbol"] == symbol]
        return list(self.open_orders)

    def fetch_order_status(self, symbol: str, order_id: str):
        return self.order_statuses.get(order_id, ("New", 0.0, 0.0))

    def fetch_order_status_by_link_id(self, symbol: str, order_link_id: str):
        for o in self.open_orders:
            if o.get("symbol") == symbol and o.get("orderLinkId") == order_link_id:
                oid = str(o["orderId"])
                st, eq, ap = self.order_statuses.get(oid, ("New", 0.0, 0.0))
                return oid, st, eq, ap
        return "", "NotFound", 0.0, 0.0

    def cancel_order(self, symbol: str, order_id: str) -> bool:
        self.cancelled_ids.append(order_id)
        before = len(self.open_orders)
        self.open_orders = [o for o in self.open_orders if o["orderId"] != order_id]
        if len(self.open_orders) < before and self.order_statuses.get(order_id, ("New", 0.0, 0.0))[0] == "New":
            self.order_statuses[order_id] = ("Cancelled", 0.0, 0.0)
        return len(self.open_orders) < before

    def cancel_all_open_orders(self, *, entry_only: bool = False) -> int:
        self.cancel_all_calls.append(entry_only)
        if not entry_only:
            n = len(self.open_orders)
            for o in self.open_orders:
                oid = o["orderId"]
                if self.order_statuses.get(oid, ("New", 0.0, 0.0))[0] == "New":
                    self.order_statuses[oid] = ("Cancelled", 0.0, 0.0)
            self.open_orders = []
            return n
        kept = []
        n = 0
        for o in self.open_orders:
            if (not bool(o.get("reduceOnly"))) or str(o.get("orderLinkId", "")).startswith(ENTRY_LINK_PREFIX):
                oid = o["orderId"]
                if self.order_statuses.get(oid, ("New", 0.0, 0.0))[0] == "New":
                    self.order_statuses[oid] = ("Cancelled", 0.0, 0.0)
                n += 1
            else:
                kept.append(o)
        self.open_orders = kept
        return n

    def place_post_only_limit(
        self, *, symbol, side, qty, price, reduce_only, order_link_id, inst, nav_usd
    ):
        self._seq += 1
        oid = f"po-{self._seq}"
        rec = {
            "orderId": oid,
            "symbol": symbol,
            "side": side,
            "qty": str(qty),
            "leavesQty": str(qty),
            "price": str(price),
            "reduceOnly": bool(reduce_only),
            "orderLinkId": order_link_id,
            "orderStatus": "New",
        }
        self.placed_post_only.append(rec)
        self.open_orders.append(rec)
        self.order_statuses[oid] = ("New", 0.0, 0.0)
        return oid, "New"

    def place_ioc_reduce_only(
        self, *, symbol, side, qty, bid1, ask1, inst, order_link_id, nav_usd
    ):
        self._seq += 1
        oid = f"ioc-{self._seq}"
        fill_px = bid1 if side == "Sell" else ask1
        rec = {
            "orderId": oid,
            "symbol": symbol,
            "side": side,
            "qty": qty,
            "fill_px": fill_px,
            "orderLinkId": order_link_id,
        }
        self.placed_ioc.append(rec)
        self.order_statuses[oid] = ("Filled", qty, fill_px)
        return oid, "Filled", qty, fill_px


class TestDeepWickSpecAndEnvelope(unittest.TestCase):
    def test_spec_universe_and_sha_deterministic(self):
        self.assertEqual(len(CANONICAL_UNIVERSE_36), 36)
        self.assertNotIn(MARKET_REF_SYMBOL, CANONICAL_UNIVERSE_36)
        self.assertEqual(len(set(CANONICAL_UNIVERSE_36)), 36)
        s1 = spec_sha256(StrategyProfile.DEEP_WICK_180_MICRO)
        s2 = spec_sha256(StrategyProfile.DEEP_WICK_200_MICRO)
        self.assertEqual(len(s1), 64)
        self.assertNotEqual(s1, s2)
        self.assertEqual(s1, spec_sha256(StrategyProfile.DEEP_WICK_180_MICRO))

    def test_envelope_sign_verify_and_fail_closed(self):
        now = datetime.datetime(2026, 12, 17, 12, 0, 0, tzinfo=datetime.timezone.utc)
        env = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_MICRO,
            max_nav_usd=200.0,
            max_order_usd=55.0,
            max_concurrent=3,
            daily_new_entry_halt_usd=5.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
            now_utc=now,
        )
        verify_envelope(
            env,
            expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
            hmac_secret=TEST_HMAC,
            now_utc=now,
            authenticated_account_id="226708813",
            nav_usd=96.5,
        )
        # Wrong HMAC key
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env,
                expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
                hmac_secret="wrong-secret",
                now_utc=now,
            )
        # Wrong account_id
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env,
                expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
                hmac_secret=TEST_HMAC,
                now_utc=now,
                authenticated_account_id="999999",
            )
        # Expired
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env,
                expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
                hmac_secret=TEST_HMAC,
                now_utc=now + datetime.timedelta(days=31),
            )
        # Wrong profile
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env,
                expected_profile=StrategyProfile.DEEP_WICK_200_MICRO,
                hmac_secret=TEST_HMAC,
                now_utc=now,
            )
        # Over NAV cap blocked for entries, allowed for reduce-only
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env,
                expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
                hmac_secret=TEST_HMAC,
                now_utc=now,
                nav_usd=250.0,
            )
        verify_envelope(
            env,
            expected_profile=StrategyProfile.DEEP_WICK_180_MICRO,
            hmac_secret=TEST_HMAC,
            now_utc=now,
            nav_usd=250.0,
            allow_nav_above_cap_for_reduce_only=True,
        )
        # CLI sign + verify roundtrip
        with tempfile.TemporaryDirectory() as td:
            out_p = Path(td) / "env.json"
            old = os.environ.get("MONDAY_ENVELOPE_HMAC_KEY")
            os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = TEST_HMAC
            try:
                rc1 = envelope_cli_main(
                    [
                        "sign",
                        "--account-id",
                        "226708813",
                        "--profile",
                        "deep_wick_180_micro",
                        "--max-nav-usd",
                        "200",
                        "--output",
                        str(out_p),
                    ]
                )
                self.assertEqual(rc1, 0)
                loaded = load_envelope(out_p)
                self.assertEqual(loaded.account_id, "226708813")
                rc2 = envelope_cli_main(
                    ["verify", "--envelope", str(out_p), "--expected-profile", "deep_wick_180_micro"]
                )
                self.assertEqual(rc2, 0)
            finally:
                if old is None:
                    os.environ.pop("MONDAY_ENVELOPE_HMAC_KEY", None)
                else:
                    os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = old


class TestDeepWickStrategyAndGuards(unittest.TestCase):
    def test_decimal_quantization(self):
        self.assertAlmostEqual(quantize_down(0.12599, 0.001), 0.125)
        self.assertAlmostEqual(quantize_up(0.12501, 0.001), 0.126)
        self.assertEqual(format_quantized(45.0 / 0.125, 1.0), "360")
        self.assertEqual(format_quantized(0.0037559, 0.000001), "0.003755")

    def test_two_stage_arming_and_concurrency_cap(self):
        now_ms = 1_765_900_000_000
        eng = _seed_warmed_engine(now_ms=now_ms)
        cb_active, reason, _ = eng.evaluate_systemic_cb(now_ms)
        self.assertFalse(cb_active, f"unexpected CB active: {reason}")

        # Dip of only -80bp (< -105bp stage-1 trigger) -> NO order armed!
        eng.update_ticker("SOLUSDT", bid1=9.919, ask1=9.921, last_px=9.920, now_ms=now_ms)
        self.assertIsNone(eng.evaluate_entry_candidate("SOLUSDT", now_ms))

        # Dip of -120bp (>= -105bp trigger) -> arms PostOnly Buy strictly at -180bp (9.820)
        eng.update_ticker("SOLUSDT", bid1=9.879, ask1=9.881, last_px=9.880, now_ms=now_ms)
        intent = eng.evaluate_entry_candidate("SOLUSDT", now_ms)
        self.assertIsNotNone(intent)
        assert intent is not None
        self.assertAlmostEqual(intent.limit_price, 9.820, places=6)
        self.assertLess(intent.limit_price, 9.881)
        self.assertLessEqual(intent.notional_usd, 45.01)
        self.assertGreaterEqual(intent.notional_usd, 40.0)

        # BTCUSDT is NEVER traded even on huge dip
        eng.update_ticker(MARKET_REF_SYMBOL, bid1=95.0, ask1=95.1, last_px=95.0, now_ms=now_ms)
        self.assertIsNone(eng.evaluate_entry_candidate(MARKET_REF_SYMBOL, now_ms))

        # Combined max_concurrent=3 across open_positions + armed_entries + in_flight
        eng.state.open_positions["ADAUSDT"] = eng.build_open_position("ADAUSDT", 4.5, 9.82, now_ms)
        eng.state.armed_entries["XRPUSDT"] = ArmedEntryOrder(
            symbol="XRPUSDT",
            order_id="o1",
            order_link_id="dw-ent-1",
            limit_price=9.82,
            qty=4.5,
            anchor_mid=10.0,
            armed_at_ms=now_ms,
            expires_at_ms=now_ms + 60_000,
        )
        # With 1 open + 1 armed + 1 in_flight = 3 -> SOLUSDT must be blocked!
        self.assertIsNone(
            eng.evaluate_entry_candidate(
                "SOLUSDT", now_ms, in_flight_symbols=frozenset({"DOGEUSDT"})
            )
        )
        # Without in_flight (only 2 occupied) -> allowed!
        self.assertIsNotNone(eng.evaluate_entry_candidate("SOLUSDT", now_ms))

        # Stale WS blocks entry fail-closed
        self.assertIsNone(eng.evaluate_entry_candidate("SOLUSDT", now_ms + 20_000))

    def test_systemic_cb_trips_on_btc_crash_and_breadth_and_wicks(self):
        now_ms = 1_765_900_000_000
        eng = _seed_warmed_engine(now_ms=now_ms)
        next_ts = eng.bars[MARKET_REF_SYMBOL][-1].ts_ms + 60_000
        # Crash BTC by -180bp in 1 bar -> trips btc_r15m <= -150bp
        eng.append_closed_bar(
            MARKET_REF_SYMBOL, Bar1m(ts_ms=next_ts, open=100.0, high=100.0, low=98.1, close=98.2)
        )
        cb_active, reason, metrics = eng.evaluate_systemic_cb(now_ms + 60_000)
        self.assertTrue(cb_active)
        self.assertIn("btc_r15m", reason or "")
        self.assertLessEqual(metrics["btc_r15m_bps"], -150.0)
        # Must block new entry while CB active
        eng.update_ticker("SOLUSDT", bid1=9.85, ask1=9.86, last_px=9.85, now_ms=now_ms + 60_000)
        self.assertIsNone(eng.evaluate_entry_candidate("SOLUSDT", now_ms + 60_000))

        # Test wick-count CB on a fresh engine (8 symbols drop >= 120bp in 1m)
        eng2 = _seed_warmed_engine(now_ms=now_ms)
        t2 = eng2.bars["SOLUSDT"][-1].ts_ms + 60_000
        for sym in CANONICAL_UNIVERSE_36[:9]:
            eng2.append_closed_bar(sym, Bar1m(ts_ms=t2, open=10.0, high=10.0, low=9.85, close=9.99))
        cb2, reason2, _ = eng2.evaluate_systemic_cb(now_ms + 60_000)
        self.assertTrue(cb2)
        self.assertIn("wicks_15m", reason2 or "")

    def test_daily_5usd_halt_and_emergency_kill_switch_and_rollover(self):
        now_ms = 1_765_900_000_000  # 2025-12-16
        eng = _seed_warmed_engine(now_ms=now_ms)
        eng.state.day_utc = "2025-12-16"
        eng.state.day_start_equity_usd = 96.5
        eng.state.peak_equity_usd = 96.5

        # Drop by -$4.90 -> still active
        h, e = eng.check_day_rollover_and_equity_halts(91.6, 91.6, now_ms)
        self.assertFalse(h)
        self.assertFalse(e)

        # Drop by -$5.05 -> halts new entries, does NOT trip emergency flatten!
        h, e = eng.check_day_rollover_and_equity_halts(91.45, 91.45, now_ms + 5_000)
        self.assertTrue(h)
        self.assertFalse(e)

        # Next UTC day rollover clears daily halt automatically!
        next_day_ms = now_ms + 86_400_000
        h, e = eng.check_day_rollover_and_equity_halts(91.45, 91.45, next_day_ms)
        self.assertFalse(h)
        self.assertFalse(e)
        self.assertAlmostEqual(eng.state.day_start_equity_usd, 91.45)

        # Drop by -$15.50 in one day -> trips emergency_paused AND never auto-clears on rollover!
        h, e = eng.check_day_rollover_and_equity_halts(75.95, 75.95, next_day_ms + 10_000)
        self.assertTrue(h)
        self.assertTrue(e)
        _, e_after = eng.check_day_rollover_and_equity_halts(75.95, 75.95, next_day_ms + 86_400_000)
        self.assertTrue(e_after)


class TestReconciliationAndExecution(unittest.TestCase):
    def _make_live_runner(self, td: str):
        now_ms = 1_765_900_000_000
        spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
        all_syms = (spec.market_ref_symbol,) + spec.universe
        insts = _make_instruments(all_syms)
        tickers = {s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0) for s in all_syms}
        pub = _FakePublicClient(insts, tickers)
        priv = _FakePrivateClient(equity=96.5)
        env = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_MICRO,
            max_nav_usd=200.0,
            max_order_usd=55.0,
            max_concurrent=3,
            daily_new_entry_halt_usd=5.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
        )
        runner = DeepWickRunner(
            profile=StrategyProfile.DEEP_WICK_180_MICRO,
            mode=ExecutionMode.LIVE_SMALL,
            state_dir=Path(td),
            public_client=pub,
            private_client=priv,  # type: ignore[arg-type]
            envelope=env,
        )
        runner.warmup_sync()
        return runner, priv, now_ms

    @staticmethod
    def _same_day_t0(runner: DeepWickRunner) -> int:
        t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
        rem_ms = 86_400_000 - (t0 % 86_400_000)
        if rem_ms <= 30_000:
            t0 += rem_ms + 1_000
            runner.state.day_utc = datetime.datetime.fromtimestamp(
                t0 / 1000.0, tz=datetime.timezone.utc
            ).strftime("%Y-%m-%d")
        return t0

    def test_reconcile_attaches_tp_handles_daily_halt_and_sl_and_emergency(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = self._same_day_t0(runner)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.85, 9.86, 9.855, t0)

            # 1. Simulate a resting armed entry that just got filled on Bybit!
            priv.open_orders.append(
                {
                    "orderId": "ent-1",
                    "symbol": "SOLUSDT",
                    "side": "Buy",
                    "qty": "4.5",
                    "leavesQty": "0.5",
                    "price": "9.82",
                    "reduceOnly": False,
                    "orderLinkId": f"{ENTRY_LINK_PREFIX}SOLUSDT-1",
                }
            )
            runner.state.armed_entries["SOLUSDT"] = ArmedEntryOrder(
                symbol="SOLUSDT",
                order_id="ent-1",
                order_link_id=f"{ENTRY_LINK_PREFIX}SOLUSDT-1",
                limit_price=9.82,
                qty=4.5,
                anchor_mid=10.0,
                armed_at_ms=t0 - 5_000,
                expires_at_ms=t0 + 55_000,
            )
            priv.positions["SOLUSDT"] = (4.0, 9.82, 9.85)
            runner._reconcile_live_sync(t0)

            # Leftover partial entry cancelled, position tracked, PostOnly reduceOnly TP posted!
            self.assertIn("ent-1", priv.cancelled_ids)
            self.assertNotIn("SOLUSDT", runner.state.armed_entries)
            self.assertIn("SOLUSDT", runner.state.open_positions)
            self.assertEqual(len(priv.placed_post_only), 1)
            tp_ord = priv.placed_post_only[0]
            self.assertEqual(tp_ord["side"], "Sell")
            self.assertTrue(tp_ord["reduceOnly"])
            self.assertAlmostEqual(float(tp_ord["price"]), 9.997, places=3)

            # 2. Simulate daily -$5.10 halt while holding another resting entry order on ADAUSDT:
            #    must cancel entry order on ADAUSDT while KEEPING protective TP order on SOLUSDT!
            priv.open_orders.append(
                {
                    "orderId": "ent-ada",
                    "symbol": "ADAUSDT",
                    "side": "Buy",
                    "qty": "4.5",
                    "leavesQty": "4.5",
                    "price": "9.82",
                    "reduceOnly": False,
                    "orderLinkId": f"{ENTRY_LINK_PREFIX}ADAUSDT-2",
                }
            )
            priv.equity = 91.35
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertTrue(runner.state.day_new_entry_halted)
            self.assertFalse(runner.state.emergency_paused)
            # Entry order cancelled, TP order still alive!
            rem_ids = {o["orderId"] for o in priv.open_orders}
            self.assertNotIn("ent-ada", rem_ids)
            self.assertIn(tp_ord["orderId"], rem_ids)

            # 3. Simulate catastrophic -8% SL breach on SOLUSDT (9.82 * 0.92 = 9.0344 -> drop to 9.00):
            #    must cancel TP first and submit IOC reduceOnly Sell, without double-counting sl_hits!
            runner.engine.update_ticker("SOLUSDT", 9.00, 9.01, 9.00, t0 + 4_000)
            runner._reconcile_live_sync(t0 + 4_000)
            self.assertIn(tp_ord["orderId"], priv.cancelled_ids)
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertEqual(priv.placed_ioc[0]["side"], "Sell")
            # Position closes on exchange on next reconcile tick -> sl_hits incremented exactly ONCE!
            priv.positions.pop("SOLUSDT", None)
            runner._reconcile_live_sync(t0 + 6_000)
            self.assertEqual(runner.state.sl_hits, 1)
            self.assertEqual(runner.state.total_trades, 1)
            self.assertNotIn("SOLUSDT", runner.state.open_positions)

            # 4. Simulate emergency -$16 loss with an open position missing from WS cache:
            #    must cancel ALL orders and flatten via REST ticker fallback!
            priv.positions["XRPUSDT"] = (4.5, 9.82, 9.50)
            runner.engine.tickers["XRPUSDT"].bid1 = 0.0
            priv.equity = 80.0
            runner._reconcile_live_sync(t0 + 8_000)
            self.assertTrue(runner.state.emergency_paused)
            self.assertIn(False, priv.cancel_all_calls)
            self.assertEqual(priv.placed_ioc[-1]["symbol"], "XRPUSDT")

    def test_private_client_guards_host_and_order_caps(self):
        env = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_MICRO,
            max_nav_usd=200.0,
            max_order_usd=50.0,
            max_concurrent=3,
            daily_new_entry_halt_usd=5.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
        )
        spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
        old_env = {k: os.environ.get(k) for k in ("BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY")}
        os.environ["BYBIT_API_KEY"] = "test-key"
        os.environ["BYBIT_API_SECRET"] = "test-secret"
        os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = TEST_HMAC
        try:
            with self.assertRaises(EnvelopeError):
                BybitV5PrivateClient(
                    envelope=env,
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    spec=spec,
                    confirm_live_small=True,
                    base_url="https://evil.example.com",
                )
            client = BybitV5PrivateClient(
                envelope=env,
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                spec=spec,
                confirm_live_small=True,
            )
            inst = InstrumentMeta("SOLUSDT", 0.01, 0.1, 0.1, 5.0)
            # Entry notional $60 > envelope max_order_usd $50 -> rejected fail-closed before HTTP!
            with self.assertRaises(EnvelopeError):
                client.place_post_only_limit(
                    symbol="SOLUSDT",
                    side="Buy",
                    qty=6.0,
                    price=10.0,
                    reduce_only=False,
                    order_link_id="dw-ent-over",
                    inst=inst,
                    nav_usd=96.5,
                )
            # Reduce-only PostOnly TP notional $60 > envelope max_order_usd $50 -> ALSO rejected fail-closed!
            with self.assertRaises(EnvelopeError):
                client.place_post_only_limit(
                    symbol="SOLUSDT",
                    side="Sell",
                    qty=6.0,
                    price=10.0,
                    reduce_only=True,
                    order_link_id="dw-tp-over",
                    inst=inst,
                    nav_usd=96.5,
                )
            # Reduce-only IOC exit notional $100 > envelope max_order_usd $50 -> ALSO rejected fail-closed!
            with self.assertRaises(EnvelopeError):
                client.place_ioc_reduce_only(
                    symbol="SOLUSDT",
                    side="Sell",
                    qty=10.0,
                    bid1=10.0,
                    ask1=10.01,
                    inst=inst,
                    order_link_id="dw-ioc-over",
                    nav_usd=96.5,
                )
            # IOC slippage rounding direction: must NEVER relax signed max_slippage_bps!
            # bid1=10.01, tick=0.01, cap=35bp -> exact floor 9.974965 -> MUST round UP to 9.98 (29.97bp <= 35bp), NOT 9.97 (39.96bp)!
            captured: List[dict] = []

            def fake_signed_req(method: str, path: str, body: str = ""):
                captured.append(json.loads(body))
                return {"result": {"orderId": f"real-ioc-{len(captured)}"}}

            client._signed_request = fake_signed_req  # type: ignore[method-assign]
            client.fetch_order_status = lambda sym, oid: ("Filled", 2.0, 10.0)  # type: ignore[method-assign]

            client.place_ioc_reduce_only(
                symbol="SOLUSDT",
                side="Sell",
                qty=2.0,
                bid1=10.01,
                ask1=10.02,
                inst=inst,
                order_link_id="dw-ioc-sell-slip",
                nav_usd=96.5,
            )
            self.assertEqual(captured[-1]["price"], "9.98")
            self.assertLessEqual((10.01 - float(captured[-1]["price"])) / 10.01 * 1e4, 35.0)

            # Buy: ask1=10.01, tick=0.01, cap=35bp -> exact ceiling 10.045035 -> MUST round DOWN to 10.04 (29.97bp <= 35bp), NOT 10.05!
            client.place_ioc_reduce_only(
                symbol="SOLUSDT",
                side="Buy",
                qty=2.0,
                bid1=10.00,
                ask1=10.01,
                inst=inst,
                order_link_id="dw-ioc-buy-slip",
                nav_usd=96.5,
            )
            self.assertEqual(captured[-1]["price"], "10.04")
            self.assertLessEqual((float(captured[-1]["price"]) - 10.01) / 10.01 * 1e4, 35.0)
        finally:
            for k, v in old_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def test_private_client_retries_10002_with_fresh_signature_and_no_retry_on_other_errors(self):
        env = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_MICRO,
            max_nav_usd=200.0,
            max_order_usd=55.0,
            max_concurrent=3,
            daily_new_entry_halt_usd=5.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
        )
        spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
        old_env = {k: os.environ.get(k) for k in ("BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY")}
        os.environ["BYBIT_API_KEY"] = "test-key"
        os.environ["BYBIT_API_SECRET"] = "test-secret"
        os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = TEST_HMAC
        try:
            client = BybitV5PrivateClient(
                envelope=env,
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                spec=spec,
                confirm_live_small=True,
            )
            self.assertEqual(client.recv_window_ms, DEFAULT_RECV_WINDOW_MS)
            self.assertEqual(client.recv_window_ms, 10_000)

            class _FakeResp:
                def __init__(self, payload: dict) -> None:
                    self._body = json.dumps(payload).encode("utf-8")

                def read(self) -> bytes:
                    return self._body

                def __enter__(self):
                    return self

                def __exit__(self, *args):
                    return False

            # 1. GET retries up to 2x on explicit retCode=10002 with fresh recv_window=10000 headers
            seen_reqs: List[dict] = []
            seq = [
                {"retCode": 10002, "retMsg": "timestamp skew 1"},
                {"retCode": 10002, "retMsg": "timestamp skew 2"},
                {"retCode": 0, "result": {"ok": True}},
            ]

            def fake_open(req, timeout=15.0):
                seen_reqs.append(dict(req.header_items()))
                return _FakeResp(seq.pop(0))

            with mock.patch.object(bybit_v5_mod._HTTPS_OPENER, "open", side_effect=fake_open):
                out = client._signed_request("GET", "/v5/account/wallet-balance", "accountType=UNIFIED")
            self.assertEqual(out["result"]["ok"], True)
            self.assertEqual(len(seen_reqs), 3)
            self.assertEqual(seen_reqs[-1]["X-bapi-recv-window"], "10000")

            # 2. POST retries at most 1x on retCode=10002, then raises on repeated 10002
            post_calls = 0

            def always_10002(req, timeout=15.0):
                nonlocal post_calls
                post_calls += 1
                return _FakeResp({"retCode": 10002, "retMsg": "timestamp skew"})

            with mock.patch.object(bybit_v5_mod._HTTPS_OPENER, "open", side_effect=always_10002):
                with self.assertRaisesRegex(RuntimeError, "10002"):
                    client._signed_request("POST", "/v5/order/create", '{"symbol":"SOLUSDT"}')
            self.assertEqual(post_calls, 2)

            # 3. Non-10002 error (e.g. 110007) or OSError MUST NEVER retry!
            non_10002_calls = 0

            def fail_110007(req, timeout=15.0):
                nonlocal non_10002_calls
                non_10002_calls += 1
                return _FakeResp({"retCode": 110007, "retMsg": "ab not enough"})

            with mock.patch.object(bybit_v5_mod._HTTPS_OPENER, "open", side_effect=fail_110007):
                with self.assertRaisesRegex(RuntimeError, "110007"):
                    client._signed_request("POST", "/v5/order/create", '{"symbol":"SOLUSDT"}')
            self.assertEqual(non_10002_calls, 1)

            net_calls = 0

            def fail_net(req, timeout=15.0):
                nonlocal net_calls
                net_calls += 1
                raise OSError("connection reset")

            with mock.patch.object(bybit_v5_mod._HTTPS_OPENER, "open", side_effect=fail_net):
                with self.assertRaises(OSError):
                    client._signed_request("POST", "/v5/order/create", '{"symbol":"SOLUSDT"}')
            self.assertEqual(net_calls, 1)
        finally:
            for k, v in old_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def test_stepped_3x_and_5x_profiles_preserve_micro_sha_and_enforce_min_nav(self):
        # Existing 1x micro spec SHA MUST remain unchanged so live signed envelopes stay valid!
        self.assertEqual(
            spec_sha256(StrategyProfile.DEEP_WICK_180_MICRO),
            "c9d50bdaaa963269ef9c981665a0e9352d71b16d6f36cc49c37e7c0fc158b0b9",
        )
        s3 = spec_for_profile(StrategyProfile.DEEP_WICK_180_3X)
        s3l = spec_for_profile(StrategyProfile.DEEP_WICK_180_3X_LEV)
        s5 = spec_for_profile(StrategyProfile.DEEP_WICK_180_5X)
        self.assertEqual((s3.clip_usd, s3.max_order_usd_cap, s3.daily_new_entry_halt_usd, s3.min_nav_usd), (135.0, 165.0, 15.0, 200.0))
        self.assertEqual(
            (s3l.clip_usd, s3l.max_concurrent, s3l.max_order_usd_cap, s3l.daily_new_entry_halt_usd, s3l.emergency_daily_loss_usd, s3l.min_nav_usd),
            (135.0, 2, 165.0, 10.0, 20.0, 60.0),
        )
        self.assertEqual((s5.clip_usd, s5.max_order_usd_cap, s5.daily_new_entry_halt_usd, s5.min_nav_usd), (225.0, 275.0, 25.0, 350.0))
        self.assertEqual(len({
            spec_sha256(StrategyProfile.DEEP_WICK_180_MICRO),
            spec_sha256(StrategyProfile.DEEP_WICK_180_3X),
            spec_sha256(StrategyProfile.DEEP_WICK_180_3X_LEV),
            spec_sha256(StrategyProfile.DEEP_WICK_180_5X),
        }), 4)

        env3l = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_3X_LEV,
            max_nav_usd=500.0,
            max_order_usd=165.0,
            max_concurrent=2,
            daily_new_entry_halt_usd=10.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
        )
        verify_envelope(
            env3l,
            expected_profile=StrategyProfile.DEEP_WICK_180_3X_LEV,
            hmac_secret=TEST_HMAC,
            authenticated_account_id="226708813",
            nav_usd=99.41,
        )
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env3l,
                expected_profile=StrategyProfile.DEEP_WICK_180_3X_LEV,
                hmac_secret=TEST_HMAC,
                authenticated_account_id="226708813",
                nav_usd=55.0,
            )
        with self.assertRaises(EnvelopeError):
            sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_3X_LEV,
                max_nav_usd=500.0,
                max_order_usd=165.0,
                max_concurrent=3,
                daily_new_entry_halt_usd=10.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )

        env5 = sign_envelope(
            account_id="226708813",
            profile=StrategyProfile.DEEP_WICK_180_5X,
            max_nav_usd=1000.0,
            max_order_usd=275.0,
            max_concurrent=3,
            daily_new_entry_halt_usd=25.0,
            max_slippage_bps=35.0,
            valid_days=30,
            hmac_secret=TEST_HMAC,
        )
        # Cannot activate 5x on a $99.41 balance (< min_nav_usd $350)!
        with self.assertRaises(EnvelopeError):
            verify_envelope(
                env5,
                expected_profile=StrategyProfile.DEEP_WICK_180_5X,
                hmac_secret=TEST_HMAC,
                authenticated_account_id="226708813",
                nav_usd=99.41,
            )
        # Passes cleanly once funded to $500!
        verify_envelope(
            env5,
            expected_profile=StrategyProfile.DEEP_WICK_180_5X,
            hmac_secret=TEST_HMAC,
            authenticated_account_id="226708813",
            nav_usd=500.0,
        )

    def test_stale_ticker_refreshes_from_rest_and_mark_px_triggers_sl(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            # Seed stale cached ticker (bid=10.0, updated 60s ago > ticker_stale_ms=30s) while live REST dropped to 8.0!
            runner.engine.update_ticker("SOLUSDT", 9.99, 10.01, 10.0, t0 - 60_000)
            runner.public_client._tickers["SOLUSDT"] = (7.99, 8.01, 8.0)  # type: ignore[attr-defined]
            priv.positions["SOLUSDT"] = (4.0, 9.82, 8.0)
            runner._reconcile_live_sync(t0)
            # Must have refreshed from REST (7.99) and triggered catastrophic SL at ~7.99 instead of stale 9.99!
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertAlmostEqual(priv.placed_ioc[0]["fill_px"], 7.99, places=2)

    def test_large_exit_is_chunked_under_envelope_max_order_usd(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            # Large orphan position ($140 notional > $55 envelope max_order_usd)
            priv.positions["SOLUSDT"] = (14.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            # Resting TP must be sliced <= $55 notional!
            self.assertEqual(len(priv.placed_post_only), 1)
            tp_notional = float(priv.placed_post_only[0]["qty"]) * float(priv.placed_post_only[0]["price"])
            self.assertLessEqual(tp_notional, 55.0)
            # Emergency flatten must chunk $140 across >= 3 IOC orders each <= $55!
            priv.equity = 75.0
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertGreaterEqual(len(priv.placed_ioc), 3)
            self.assertAlmostEqual(sum(o["qty"] for o in priv.placed_ioc), 14.0, places=4)
            for o in priv.placed_ioc:
                self.assertLessEqual(o["qty"] * 10.01, 55.0)

    def test_pre_expiry_winddown_blocks_entries_and_flattens_positions(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None and runner.envelope is not None
            exp_dt = datetime.datetime.fromisoformat(runner.envelope.expires_at_utc)
            # 1h before expiry (< 2h stop window, > 15m flatten window): blocks entries & cancels resting entry
            t_block = int((exp_dt - datetime.timedelta(minutes=60)).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t_block
            priv.open_orders.append(
                {
                    "orderId": "ent-exp",
                    "symbol": "ADAUSDT",
                    "side": "Buy",
                    "qty": "4.0",
                    "leavesQty": "4.0",
                    "price": "9.82",
                    "reduceOnly": False,
                    "orderLinkId": f"{ENTRY_LINK_PREFIX}ADAUSDT-1",
                }
            )
            runner.state.armed_entries["ADAUSDT"] = ArmedEntryOrder(
                symbol="ADAUSDT",
                order_id="ent-exp",
                order_link_id=f"{ENTRY_LINK_PREFIX}ADAUSDT-1",
                limit_price=9.82,
                qty=4.0,
                anchor_mid=10.0,
                armed_at_ms=t_block - 1_000,
                expires_at_ms=t_block + 59_000,
            )
            runner._reconcile_live_sync(t_block)
            self.assertNotIn("ADAUSDT", runner.state.armed_entries)
            self.assertFalse(runner.state.emergency_paused)

            # 10m before expiry (< 15m flatten window): flattens open position while envelope is still valid!
            t_flat = int((exp_dt - datetime.timedelta(minutes=10)).timestamp() * 1000)
            runner.engine.update_ticker("SOLUSDT", 9.95, 9.96, 9.955, t_flat)
            priv.positions["SOLUSDT"] = (4.0, 9.82, 9.95)
            runner._reconcile_live_sync(t_flat)
            self.assertTrue(runner.state.emergency_paused)
            self.assertEqual(runner.state.emergency_pause_reason, "envelope_pre_expiry_winddown")
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertEqual(priv.placed_ioc[0]["symbol"], "SOLUSDT")

    def test_cancel_race_preserves_concurrency_slot_when_entry_filled_mid_cancel(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            # Set up expired entry that actually FILLED between fetch_open_positions and cancel_order!
            runner.state.armed_entries["SOLUSDT"] = ArmedEntryOrder(
                symbol="SOLUSDT",
                order_id="ent-race",
                order_link_id=f"{ENTRY_LINK_PREFIX}SOLUSDT-race",
                limit_price=9.82,
                qty=4.0,
                anchor_mid=10.0,
                armed_at_ms=t0 - 65_000,
                expires_at_ms=t0 - 1_000,
            )
            priv.order_statuses["ent-race"] = ("Filled", 4.0, 9.82)
            # First fetch_open_positions returns empty (stale snapshot); second refresh after status check sees SOL!
            calls = {"n": 0}
            def racing_positions():
                calls["n"] += 1
                return {} if calls["n"] == 1 else {"SOLUSDT": (4.0, 9.82, 9.85)}
            priv.fetch_open_positions = racing_positions  # type: ignore[method-assign]
            runner.engine.update_ticker("SOLUSDT", 9.85, 9.86, 9.855, t0)
            runner._reconcile_live_sync(t0)
            # Slot must seamlessly transition to open_positions in the SAME reconcile pass!
            self.assertIn("SOLUSDT", runner.state.open_positions)
            self.assertNotIn("SOLUSDT", runner.state.armed_entries)
            # With max_concurrent=1, ADAUSDT must NOT be allowed to arm!
            runner.engine.update_ticker("ADAUSDT", 9.85, 9.86, 9.85, t0)
            self.assertIsNone(
                runner.engine.evaluate_entry_candidate("ADAUSDT", t0, max_concurrent_cap=1)
            )

    def test_partial_exit_fills_accumulate_full_volume_and_realized_pnl(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.85, 9.86, 9.855, t0)
            # Open 4.0 qty @ 10.00 -> TP at 10.18
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            tp1_id = runner.state.open_positions["SOLUSDT"].tp_order_id
            assert tp1_id is not None

            # Partial TP fill #1: 2.0 sold @ 10.18 -> remaining 2.0 on exchange
            priv.order_statuses[tp1_id] = ("PartiallyFilled", 2.0, 10.18)
            priv.positions["SOLUSDT"] = (2.0, 10.0, 10.18)
            runner._reconcile_live_sync(t0 + 2_000)
            tp2_id = runner.state.open_positions["SOLUSDT"].tp_order_id
            assert tp2_id is not None

            # Partial TP fill #2: remaining 2.0 sold @ 10.18 -> position flat
            priv.order_statuses[tp2_id] = ("Filled", 2.0, 10.18)
            priv.positions.pop("SOLUSDT")
            runner._reconcile_live_sync(t0 + 4_000)

            # Full 4.0 qty round-trip volume = 4*(10.00 + 10.18) = 80.72, net = 4*0.18 - 80.72*0.0002 = 0.703856!
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 80.72, places=3)
            self.assertAlmostEqual(runner.state.cumulative_realized_pnl_usd, 0.703856, places=4)
            self.assertEqual(runner.state.total_trades, 1)

    def test_graceful_shutdown_waits_for_inflight_order_thread_before_cancel(self):
        import threading

        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            entered = threading.Event()
            release = threading.Event()
            orig_place = priv.place_post_only_limit

            def slow_place(**kwargs):
                entered.set()
                release.wait(timeout=3.0)
                return orig_place(**kwargs)

            priv.place_post_only_limit = slow_place  # type: ignore[method-assign]

            async def fake_ws_loop():
                t_now = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
                runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t_now)
                await runner._maybe_arm_entry("SOLUSDT", t_now)
                await runner._stop_event.wait()

            async def fake_reconcile_loop():
                await runner._stop_event.wait()

            runner._ws_loop = fake_ws_loop  # type: ignore[method-assign]
            runner._reconcile_loop = fake_reconcile_loop  # type: ignore[method-assign]

            async def _run():
                run_task = asyncio.create_task(runner.run())
                while not entered.is_set():
                    await asyncio.sleep(0.01)
                # Trigger shutdown while place_post_only_limit is STILL blocked inside worker thread!
                runner._stop_event.set()
                await asyncio.sleep(0.05)
                # Release worker thread; shutdown MUST wait for it and THEN cancel the created order!
                release.set()
                await run_task

            asyncio.run(_run())
            self.assertEqual(len(priv.open_orders), 0)
            self.assertEqual(len(priv.placed_post_only), 1)
            self.assertIn(True, priv.cancel_all_calls)

    def test_unexpected_background_task_exit_surfaces_exception(self):
        with tempfile.TemporaryDirectory() as td:
            runner, _priv, _ = self._make_live_runner(td)

            async def crashing_ws():
                await asyncio.sleep(0.02)
                raise ValueError("synthetic fatal ws crash")

            async def idle_rec():
                await runner._stop_event.wait()

            runner._ws_loop = crashing_ws  # type: ignore[method-assign]
            runner._reconcile_loop = idle_rec  # type: ignore[method-assign]

            with self.assertRaises(ValueError):
                asyncio.run(runner.run(max_runtime_seconds=2.0))

    def test_emergency_flatten_reconciles_closed_position_and_stats(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.90, 9.91, 9.90, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 9.90)
            runner._reconcile_live_sync(t0)
            self.assertIn("SOLUSDT", runner.state.open_positions)

            # Simulate real exchange closing the position when IOC flatten executes!
            orig_ioc = priv.place_ioc_reduce_only

            def closing_ioc(**kwargs):
                res = orig_ioc(**kwargs)
                priv.positions.pop(kwargs["symbol"], None)
                return res

            priv.place_ioc_reduce_only = closing_ioc  # type: ignore[method-assign]
            priv.equity = 75.0
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertTrue(runner.state.emergency_paused)
            self.assertNotIn("SOLUSDT", runner.state.open_positions)
            self.assertEqual(runner.state.total_trades, 1)
            # Entry 4*10=40, exit 4*9.90=39.60 -> vol=79.60, gross=-0.40, fee=40*0.0002+39.6*0.00055=0.02978 -> net=-0.42978
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 79.60, places=3)
            self.assertAlmostEqual(runner.state.cumulative_realized_pnl_usd, -0.42978, places=4)
            persisted_status = json.loads((Path(td) / "status.json").read_text(encoding="utf-8"))
            self.assertEqual(persisted_status["open_positions_count"], 0)
            self.assertEqual(persisted_status["total_trades"], 1)

    def test_chunked_ioc_exit_accumulates_multi_price_fills_accurately(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t0)
            # 10.0 qty @ 10.00 exceeds $55 max_order_usd -> split into 2 IOC chunks!
            priv.positions["SOLUSDT"] = (10.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]
            # Force TTL expiry and simulate chunk 1 filling 5.4@10.00 and chunk 2 filling 4.6@9.98!
            t_ttl = pos.deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t_ttl)
            chunk_fills = [(5.4, 10.00), (4.6, 9.98)]

            def staged_ioc(**kwargs):
                idx = len(priv.placed_ioc)
                priv._seq += 1
                oid = f"ioc-chunk-{priv._seq}"
                ex_q, ex_px = chunk_fills[idx]
                priv.placed_ioc.append({"orderId": oid, "qty": ex_q, "fill_px": ex_px})
                priv.order_statuses[oid] = ("Filled", ex_q, ex_px)
                return oid, "Filled", ex_q, ex_px

            priv.place_ioc_reduce_only = staged_ioc  # type: ignore[method-assign]
            runner._reconcile_live_sync(t_ttl)
            self.assertEqual(len(priv.placed_ioc), 2)
            # Exchange confirms flat on next reconcile tick
            priv.positions.pop("SOLUSDT", None)
            runner._reconcile_live_sync(t_ttl + 2_000)
            # Exact weighted net: (5.4*10.00 + 4.6*9.98) - 100.0 - (100*0.0002 + 99.908*0.00055) = -0.1669494!
            self.assertEqual(runner.state.total_trades, 1)
            self.assertEqual(runner.state.ttl_hits, 1)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 199.908, places=3)
            self.assertAlmostEqual(runner.state.cumulative_realized_pnl_usd, -0.1669494, places=5)

    def test_kline_gap_blocks_entries_until_rest_backfill_restores_continuity(self):
        with tempfile.TemporaryDirectory() as td:
            runner, _priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            # Jump forward 30 minutes (simulating WS outage) and append 1 new bar -> 30m gap!
            t_gap = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000) + 30 * 60_000
            gap_bar_ts = ((t_gap // 60_000) - 1) * 60_000
            for sym in runner.engine.all_tracked:
                px = 100.0 if sym == MARKET_REF_SYMBOL else 10.0
                runner.engine.append_closed_bar(sym, Bar1m(ts_ms=gap_bar_ts, open=px, high=px, low=px, close=px))
            runner.state.ws_last_msg_ms = t_gap
            runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t_gap)

            # Continuity check MUST fail closed and block entries until backfilled!
            ok_warm, _ = runner.engine.is_warmed_up(t_gap)
            self.assertFalse(ok_warm)
            cb_active, cb_reason, _ = runner.engine.evaluate_systemic_cb(t_gap)
            self.assertTrue(cb_active)
            self.assertIn("kline_window_incomplete_or_stale", cb_reason or "")
            self.assertIsNone(runner.engine.evaluate_entry_candidate("SOLUSDT", t_gap))

            # REST backfill restores contiguous 1m bars -> continuity & entry arming recover!
            added = runner.backfill_klines_sync(now_ms=t_gap)
            self.assertGreater(added, 0)
            ok_after, _ = runner.engine.is_warmed_up(t_gap)
            self.assertTrue(ok_after)
            cb_after, _, _ = runner.engine.evaluate_systemic_cb(t_gap)
            self.assertFalse(cb_after)
            self.assertIsNotNone(runner.engine.evaluate_entry_candidate("SOLUSDT", t_gap))

    def test_state_io_refuses_symlinks_without_modifying_target(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            victim = base / "victim.txt"
            victim.write_text("UNTOUCHED", encoding="utf-8")
            state_dir = base / "state"
            state_dir.mkdir()
            # Pre-plant fixed .tmp symlink, ledger symlink, and lock symlink inside state_dir!
            (state_dir / "state.json.tmp").symlink_to(victim)
            (state_dir / "ledger.jsonl").symlink_to(victim)
            (state_dir / ".runtime.lock").symlink_to(victim)

            atomic_write_json(state_dir / "state.json", {"ok": True}, mode=0o600)
            self.assertEqual(victim.read_text(encoding="utf-8"), "UNTOUCHED")
            self.assertEqual(json.loads((state_dir / "state.json").read_text(encoding="utf-8")), {"ok": True})

            with self.assertRaises(OSError):
                append_jsonl(state_dir / "ledger.jsonl", {"event": "attack"})
            with self.assertRaises(OSError):
                _acquire_state_lock(state_dir)
            self.assertEqual(victim.read_text(encoding="utf-8"), "UNTOUCHED")

    def test_emergency_flatten_not_blocked_by_kline_backfill(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            # Advance 30m so klines are stale, AND rig kline backfill to fail loudly if invoked synchronously!
            t_gap = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000) + 30 * 60_000
            runner.state.ws_last_msg_ms = t_gap
            runner.engine.update_ticker("SOLUSDT", 9.50, 9.51, 9.50, t_gap)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 9.50)

            def forbidden_backfill(*args, **kwargs):
                raise AssertionError("kline backfill must not block emergency reconcile")

            runner.public_client.fetch_closed_1m_klines = forbidden_backfill  # type: ignore[method-assign]
            # Drop >25% from peak so emergency_paused trips deterministically even across UTC midnight rollover.
            priv.equity = 70.0
            runner._reconcile_live_sync(t_gap)
            self.assertTrue(runner.state.emergency_paused)
            self.assertIn(False, priv.cancel_all_calls)
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertEqual(priv.placed_ioc[0]["symbol"], "SOLUSDT")

    def test_position_handover_preserves_occupancy_when_exit_meta_fails(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.state.armed_entries["SOLUSDT"] = ArmedEntryOrder(
                symbol="SOLUSDT",
                order_id="ent-sol-1",
                order_link_id=f"{ENTRY_LINK_PREFIX}SOLUSDT-1",
                limit_price=9.82,
                qty=4.0,
                anchor_mid=10.0,
                armed_at_ms=t0 - 5_000,
                expires_at_ms=t0 + 55_000,
            )
            # SOL filled on exchange, ticker is stale so _resolve_exit_meta tries public REST and raises OSError!
            priv.positions["SOLUSDT"] = (4.0, 9.82, 9.85)
            runner.engine.update_ticker("SOLUSDT", 9.85, 9.86, 9.85, t0 - 60_000)

            def failing_tickers(symbols):
                raise OSError("transient public REST outage")

            runner.public_client.fetch_tickers = failing_tickers  # type: ignore[method-assign]
            runner._reconcile_live_sync(t0)

            # Even though _resolve_exit_meta failed (marking reconcile unhealthy), SOLUSDT must ALREADY
            # occupy open_positions and block ADAUSDT under max_concurrent=1!
            self.assertFalse(runner._reconcile_healthy)
            self.assertIn("SOLUSDT", runner.state.open_positions)
            self.assertNotIn("SOLUSDT", runner.state.armed_entries)
            runner.engine.update_ticker("ADAUSDT", 9.85, 9.86, 9.85, t0)
            self.assertIsNone(
                runner.engine.evaluate_entry_candidate("ADAUSDT", t0, max_concurrent_cap=1)
            )

    def test_closed_position_preserved_on_order_status_error_and_reconciled_on_retry(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            tp_oid = runner.state.open_positions["SOLUSDT"].tp_order_id
            assert tp_oid is not None

            # Position closes on exchange via TP, but first fetch_order_status throws OSError!
            priv.positions.pop("SOLUSDT")
            priv.order_statuses[tp_oid] = ("Filled", 4.0, 10.18)
            orig_fetch = priv.fetch_order_status
            fail_once = {"done": False}

            def flaky_status(sym: str, oid: str):
                if not fail_once["done"] and oid == tp_oid:
                    fail_once["done"] = True
                    raise OSError("temporary exchange status timeout")
                return orig_fetch(sym, oid)

            priv.fetch_order_status = flaky_status  # type: ignore[method-assign]
            runner._reconcile_live_sync(t0 + 2_000)
            # Position MUST still be tracked until reconciliation succeeds, and reconcile_healthy must be False!
            self.assertFalse(runner._reconcile_healthy)
            self.assertIn("SOLUSDT", runner.state.open_positions)
            self.assertEqual(runner.state.total_trades, 0)

            # Retry after network recovers -> cleanly records trade, TP hit, and cooldown!
            runner._reconcile_live_sync(t0 + 4_000)
            self.assertNotIn("SOLUSDT", runner.state.open_positions)
            self.assertEqual(runner.state.total_trades, 1)
            self.assertEqual(runner.state.tp_hits, 1)
            self.assertGreater(runner.state.symbol_cooldown_until_ms.get("SOLUSDT", 0), t0)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 80.72, places=3)

    def test_incremental_ioc_fill_uses_cumulative_notional_delta(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]

            # Trigger TTL exit: initial IOC poll reports partial fill 2.0 @ 10.00 (cum notional 20.00);
            # subsequent poll reports cumulative 4.0 @ 9.99 (cum notional 39.96 -> delta 19.96, NOT 19.98)!
            t_ttl = pos.deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t_ttl)

            def partial_then_full_ioc(**kwargs):
                oid = "ioc-inc-1"
                priv.placed_ioc.append({"orderId": oid, "qty": kwargs["qty"]})
                priv.order_statuses[oid] = ("Filled", 4.0, 9.99)
                return oid, "PartiallyFilled", 2.0, 10.00

            priv.place_ioc_reduce_only = partial_then_full_ioc  # type: ignore[method-assign]
            runner._reconcile_live_sync(t_ttl)
            # Position finishes closing on exchange on next tick
            priv.positions.pop("SOLUSDT")
            runner._reconcile_live_sync(t_ttl + 2_000)

            # Exact exit notional = 39.96, volume = 40.0 + 39.96 = 79.96
            # Exact fee = 40.0*0.0002 + 39.96*0.00055 = 0.008 + 0.021978 = 0.029978
            # Exact net = (39.96 - 40.0) - 0.029978 = -0.069978!
            self.assertEqual(runner.state.total_trades, 1)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 79.96, places=4)
            self.assertAlmostEqual(runner.state.cumulative_realized_pnl_usd, -0.069978, places=6)

    def test_order_status_failure_after_create_preserves_concurrency_slot(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            env = sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                max_nav_usd=200.0,
                max_order_usd=55.0,
                max_concurrent=1,
                daily_new_entry_halt_usd=5.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )
            old_env = {k: os.environ.get(k) for k in ("BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY")}
            os.environ["BYBIT_API_KEY"] = "test-key"
            os.environ["BYBIT_API_SECRET"] = "test-secret"
            os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = TEST_HMAC
            try:
                real_priv = BybitV5PrivateClient(
                    envelope=env,
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    spec=spec,
                    confirm_live_small=True,
                )
                real_priv.verify_account_and_envelope = lambda allow_nav_above_cap=False: ("226708813", 96.5, 96.5)  # type: ignore[method-assign]
                real_priv.cancel_all_open_orders = lambda entry_only=False: 0  # type: ignore[method-assign]
                created_orders: List[dict] = []

                def fake_signed_req(method: str, path: str, body: str = ""):
                    if path == "/v5/order/create":
                        created_orders.append(json.loads(body))
                        return {"result": {"orderId": f"real-ent-{len(created_orders)}"}}
                    raise OSError("status query network failure")

                real_priv._signed_request = fake_signed_req  # type: ignore[method-assign]

                runner = DeepWickRunner(
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    mode=ExecutionMode.LIVE_SMALL,
                    state_dir=Path(td),
                    public_client=pub,
                    private_client=real_priv,
                    envelope=env,
                )
                runner.warmup_sync()
                assert runner.engine is not None
                t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
                runner.state.ws_last_msg_ms = t0
                runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)
                runner.engine.update_ticker("ADAUSDT", 9.87, 9.88, 9.875, t0)

                # SOL creates order, then fetch_order_status throws -> MUST keep SOL in armed_entries!
                asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
                self.assertEqual(len(created_orders), 1)
                self.assertIn("SOLUSDT", runner.state.armed_entries)
                self.assertEqual(runner.state.armed_entries["SOLUSDT"].order_id, "real-ent-1")

                # With max_concurrent=1, ADA MUST be blocked immediately!
                asyncio.run(runner._maybe_arm_entry("ADAUSDT", t0))
                self.assertEqual(len(created_orders), 1)
                self.assertNotIn("ADAUSDT", runner.state.armed_entries)
            finally:
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

    def test_partial_chunked_ioc_failure_persists_earlier_chunk_fill(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t0)
            priv.positions["SOLUSDT"] = (10.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]

            # Chunk 1 fills 5.4@9.97, Chunk 2 times out!
            t_ttl = pos.deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 10.00, 10.01, 10.00, t_ttl)
            calls = {"n": 0}

            def fail_second_chunk(**kwargs):
                calls["n"] += 1
                if calls["n"] == 1:
                    priv.order_statuses["ioc-c1"] = ("Filled", 5.4, 9.97)
                    return "ioc-c1", "Filled", 5.4, 9.97
                raise TimeoutError("chunk 2 timeout")

            priv.place_ioc_reduce_only = fail_second_chunk  # type: ignore[method-assign]
            runner._reconcile_live_sync(t_ttl)
            self.assertFalse(runner._reconcile_healthy)

            # Chunk 1 fill MUST already be accounted in memory AND persisted in state.json!
            self.assertAlmostEqual(pos.cum_closed_qty, 5.4, places=4)
            self.assertAlmostEqual(pos.cum_exit_notional_usd, 5.4 * 9.97, places=4)
            self.assertAlmostEqual(pos.qty, 4.6, places=4)
            self.assertIn("ioc-c1", pos.exit_order_accounted_qty)
            persisted = json.loads((Path(td) / "state.json").read_text(encoding="utf-8"))
            self.assertAlmostEqual(persisted["open_positions"]["SOLUSDT"]["cum_closed_qty"], 5.4, places=4)

    def test_shadow_reconcile_rolls_over_utc_day_without_trades(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            runner = DeepWickRunner(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                mode=ExecutionMode.SHADOW,
                state_dir=Path(td),
                public_client=pub,
            )
            runner.warmup_sync()
            assert runner.engine is not None
            # Simulate daily halt with zero open positions on day 1
            runner.state.day_utc = "2026-12-17"
            runner.state.day_start_equity_usd = 100.0
            runner.state.equity_usd = 94.5
            runner.state.day_new_entry_halted = True
            runner.state.day_halt_reason = "daily_pnl_-5.50usd_le_-5.00usd"

            # Advance across UTC midnight to 2026-12-18 with zero open positions -> halt MUST clear!
            next_day_ms = int(
                datetime.datetime(2026, 12, 18, 0, 5, 0, tzinfo=datetime.timezone.utc).timestamp() * 1000
            )
            runner._reconcile_shadow_sync(next_day_ms)
            self.assertEqual(runner.state.day_utc, "2026-12-18")
            self.assertFalse(runner.state.day_new_entry_halted)
            self.assertAlmostEqual(runner.state.day_start_equity_usd, 94.5, places=4)

    def test_graceful_shutdown_protects_position_filled_during_final_cancel(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            orig_cancel_all = priv.cancel_all_open_orders
            filled_on_shutdown = {"done": False}

            def cancel_with_late_fill(*, entry_only: bool = False) -> int:
                n = orig_cancel_all(entry_only=entry_only)
                # Simulate an entry filling right as graceful shutdown cancels resting orders!
                if entry_only and not filled_on_shutdown["done"] and runner._stop_event.is_set():
                    filled_on_shutdown["done"] = True
                    priv.positions["SOLUSDT"] = (4.0, 9.82, 9.85)
                return n

            priv.cancel_all_open_orders = cancel_with_late_fill  # type: ignore[method-assign]

            async def idle_ws():
                await runner._stop_event.wait()

            async def idle_rec():
                await runner._stop_event.wait()

            runner._ws_loop = idle_ws  # type: ignore[method-assign]
            runner._reconcile_loop = idle_rec  # type: ignore[method-assign]

            final_status = asyncio.run(runner.run(max_runtime_seconds=0.05))
            self.assertIn("SOLUSDT", runner.state.open_positions)
            self.assertEqual(final_status["open_positions_count"], 1)
            tp_orders = [o for o in priv.placed_post_only if o["symbol"] == "SOLUSDT" and o["reduceOnly"]]
            self.assertEqual(len(tp_orders), 1)
            self.assertEqual(tp_orders[0]["side"], "Sell")

    def test_stale_position_snapshot_does_not_restore_already_filled_ioc_qty(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]
            # Simulate an already-submitted IOC order whose initial query saw 0, while on the next tick
            # ex_positions lags at 2.0 even though fetch_order_status already confirms all 4.0 filled @ 10.0!
            pos.pending_exit_reason = "ttl_60m"
            pos.last_exit_order_id = "ioc-lag-1"
            pos.exit_order_accounted_qty["ioc-lag-1"] = 0.0
            pos.exit_order_accounted_notional_usd["ioc-lag-1"] = 0.0
            priv.order_statuses["ioc-lag-1"] = ("Filled", 4.0, 10.0)
            priv.positions["SOLUSDT"] = (2.0, 10.0, 10.0)

            runner._reconcile_live_sync(t0 + 2_000)
            # pos.qty MUST stay 0.0 (NOT restored back to stale 2.0!) and no extra IOC submitted!
            self.assertAlmostEqual(pos.qty, 0.0, places=6)
            self.assertAlmostEqual(pos.cum_closed_qty, 4.0, places=6)
            self.assertEqual(len(priv.placed_ioc), 0)

            # Next tick exchange catches up to flat -> exact volume 80.0 (NOT 120.0)!
            priv.positions.pop("SOLUSDT")
            runner._reconcile_live_sync(t0 + 4_000)
            self.assertEqual(runner.state.total_trades, 1)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 80.0, places=4)

    def test_reconcile_failure_or_staleness_blocks_new_entries(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)

            # 1. Stale last_reconcile_ms (2 minutes ago) -> MUST block new entry!
            runner.state.last_reconcile_ms = t0 - 120_000
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 0)

            # 2. Failed reconcile sets _reconcile_healthy=False -> MUST block even with fresh timestamp!
            runner.state.last_reconcile_ms = t0
            runner._reconcile_healthy = False
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 0)

            # 3. Once reconciliation succeeds again, entry arming resumes cleanly!
            runner._reconcile_live_sync(t0)
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 1)
            self.assertIn("SOLUSDT", runner.state.armed_entries)

    def test_lagging_ioc_status_deduplicates_unattributed_shrink_and_exits_remaining(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]

            # Simulate IOC already submitted whose status initially returns Unknown/0 while exchange
            # already shrank to 2.0 on tick 1, then on tick 2 exchange is at 1.0 and IOC catches up to 3.0!
            pos.pending_exit_reason = "ttl_60m"
            pos.last_exit_order_id = "ioc-orig-1"
            pos.exit_order_accounted_qty["ioc-orig-1"] = 0.0
            pos.exit_order_accounted_notional_usd["ioc-orig-1"] = 0.0
            priv.order_statuses["ioc-orig-1"] = ("Unknown", 0.0, 0.0)
            priv.positions["SOLUSDT"] = (2.0, 10.0, 10.0)

            # On tick 1, make the retry IOC return Unknown/0 so we test pure unattributed shrink -> catchup.
            def pending_ioc(**kwargs):
                priv._seq += 1
                oid = f"ioc-retry-{priv._seq}"
                priv.placed_ioc.append({"orderId": oid, "qty": kwargs["qty"], "orderLinkId": kwargs["order_link_id"]})
                priv.order_statuses[oid] = ("Unknown", 0.0, 0.0)
                return oid, "Unknown", 0.0, 0.0

            priv.place_ioc_reduce_only = pending_ioc  # type: ignore[method-assign]
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertAlmostEqual(pos.qty, 2.0, places=6)
            self.assertAlmostEqual(pos.unattributed_closed_qty, 2.0, places=6)
            self.assertAlmostEqual(priv.placed_ioc[-1]["qty"], 2.0, places=6)

            # Tick 2: exchange has 1.0 remaining and original IOC catches up to cumulative 3.0 @ 9.98!
            # Deduplication MUST absorb unattributed=2.0 and leave pos.qty=1.0 (NOT 0.0!), actively exiting 1.0!
            priv.positions["SOLUSDT"] = (1.0, 10.0, 9.98)
            priv.order_statuses["ioc-orig-1"] = ("PartiallyFilled", 3.0, 9.98)
            runner._reconcile_live_sync(t0 + 4_000)
            self.assertAlmostEqual(pos.unattributed_closed_qty, 0.0, places=6)
            self.assertAlmostEqual(pos.cum_closed_qty, 3.0, places=6)
            self.assertAlmostEqual(pos.qty, 1.0, places=6)
            self.assertAlmostEqual(priv.placed_ioc[-1]["qty"], 1.0, places=6)

            # Tick 3: retry IOC fills final 1.0 @ 9.97 and exchange is flat -> exact total_closed_qty == 4.0!
            last_retry_oid = priv.placed_ioc[-1]["orderId"]
            priv.order_statuses[last_retry_oid] = ("Filled", 1.0, 9.97)
            priv.positions.pop("SOLUSDT")
            runner._reconcile_live_sync(t0 + 6_000)
            self.assertEqual(runner.state.total_trades, 1)
            # Exact exit notional = 3*9.98 + 1*9.97 = 39.91, total_vol = 40.0 + 39.91 = 79.91!
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 79.91, places=4)

    def test_ioc_order_link_ids_are_unique_across_10s_retry_boundary(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            inst = runner.instruments["SOLUSDT"]
            t1 = 1_765_900_000_000
            t2 = t1 + 10_000  # Exact 10-second modulo boundary that previously collided!
            runner._submit_chunked_ioc_exit(
                sym="SOLUSDT", side="Sell", qty=4.0, bid1=10.0, ask1=10.01,
                inst=inst, link_tag="ttl", nav_usd=96.5, now_ms=t1,
            )
            runner._submit_chunked_ioc_exit(
                sym="SOLUSDT", side="Sell", qty=4.0, bid1=10.0, ask1=10.01,
                inst=inst, link_tag="ttl", nav_usd=96.5, now_ms=t2,
            )
            ids = [o["orderLinkId"] for o in priv.placed_ioc]
            self.assertEqual(len(ids), 2)
            self.assertNotEqual(ids[0], ids[1])
            for lid in ids:
                self.assertTrue(lid.startswith("dw-ex-"))
                self.assertLessEqual(len(lid), 36)

    def test_create_response_lost_preserves_concurrency_slot_and_resolves_by_link_id(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            # Restrict envelope concurrency to 1
            runner.envelope = sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                max_nav_usd=200.0,
                max_order_usd=55.0,
                max_concurrent=1,
                daily_new_entry_halt_usd=5.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)
            runner.engine.update_ticker("ADAUSDT", 9.87, 9.88, 9.875, t0)
            orig_place = priv.place_post_only_limit

            def create_then_drop_response(**kwargs):
                # Exchange actually creates the order, then TCP response drops!
                orig_place(**kwargs)
                raise OSError("connection reset after exchange accepted /v5/order/create")

            priv.place_post_only_limit = create_then_drop_response  # type: ignore[method-assign]
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 1)
            self.assertIn("SOLUSDT", runner.state.armed_entries)
            self.assertEqual(runner.state.armed_entries["SOLUSDT"].order_id, "")
            self.assertFalse(runner._reconcile_healthy)

            # Subsequent ADA dip MUST be blocked (zero 2nd order created)!
            asyncio.run(runner._maybe_arm_entry("ADAUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 1)
            self.assertNotIn("ADAUSDT", runner.state.armed_entries)

            # Next reconcile resolves SOL order_id via orderLinkId and keeps concurrency occupied!
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertTrue(runner._reconcile_healthy)
            self.assertIn("SOLUSDT", runner.state.armed_entries)
            self.assertEqual(runner.state.armed_entries["SOLUSDT"].order_id, priv.placed_post_only[0]["orderId"])
            asyncio.run(runner._maybe_arm_entry("ADAUSDT", t0 + 2_000))
            self.assertEqual(len(priv.placed_post_only), 1)

    def test_cross_mode_state_reuse_is_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            shadow_runner = DeepWickRunner(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                mode=ExecutionMode.SHADOW,
                state_dir=Path(td),
                public_client=pub,
            )
            shadow_runner.warmup_sync()
            # Attempting to start LIVE_SMALL against the same state_dir MUST fail closed!
            priv = _FakePrivateClient(equity=96.5)
            env = sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                max_nav_usd=200.0,
                max_order_usd=55.0,
                max_concurrent=3,
                daily_new_entry_halt_usd=5.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )
            with self.assertRaises(EnvelopeError):
                DeepWickRunner(
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    mode=ExecutionMode.LIVE_SMALL,
                    state_dir=Path(td),
                    public_client=pub,
                    private_client=priv,  # type: ignore[arg-type]
                    envelope=env,
                )

    def test_unsettled_short_blocks_new_entries_until_exchange_confirms_flat(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("ADAUSDT", 9.99, 10.01, 10.0, t0)
            runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)
            # Unexpected short on ADA whose Buy IOC fills 0 (short remains open on exchange!)
            priv.positions["ADAUSDT"] = (-4.0, 10.0, 10.0)
            priv.place_ioc_reduce_only = lambda **kw: ("ioc-zero", "Cancelled", 0.0, 0.0)  # type: ignore[method-assign]
            runner._reconcile_live_sync(t0)
            self.assertIn("ADAUSDT", runner._unsettled_short_symbols)
            # New SOL entry MUST be blocked while unexpected short remains unsettled!
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
            self.assertEqual(len(priv.placed_post_only), 0)

            # Once exchange confirms short is flat, entries may resume cleanly!
            priv.positions.pop("ADAUSDT")
            runner._reconcile_live_sync(t0 + 2_000)
            self.assertEqual(len(runner._unsettled_short_symbols), 0)
            asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0 + 2_000))
            self.assertEqual(len(priv.placed_post_only), 1)

    def test_operator_flatten_reconciles_tracked_position_volume_and_pnl(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None and runner.envelope is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.0, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)

            env_path = Path(td) / "envelope.json"
            save_envelope(runner.envelope, env_path)
            orig_ioc = priv.place_ioc_reduce_only

            def closing_ioc(**kwargs):
                res = orig_ioc(**kwargs)
                priv.positions.pop(kwargs["symbol"], None)
                return res

            priv.place_ioc_reduce_only = closing_ioc  # type: ignore[method-assign]
            runner.public_client._tickers["SOLUSDT"] = (10.0, 10.0, 10.0)  # type: ignore[attr-defined]

            summary = run_flatten(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                envelope_path=env_path,
                state_dir=Path(td),
                confirm_live_small=True,
                reason="unit_test_flatten",
                public_client=runner.public_client,
                private_client=priv,  # type: ignore[arg-type]
                sleep_sec=0.0,
            )
            self.assertEqual(summary["remaining_open_positions"], 0)
            persisted = json.loads((Path(td) / "state.json").read_text(encoding="utf-8"))
            self.assertEqual(persisted["open_positions"], {})
            self.assertEqual(persisted["total_trades"], 1)
            # 4@10 entry + 4@10 exit -> vol = 80.0, fee = 40*0.0002 + 40*0.00055 = 0.03 -> net = -0.03!
            self.assertAlmostEqual(persisted["cumulative_volume_usd"], 80.0, places=4)
            self.assertAlmostEqual(persisted["cumulative_realized_pnl_usd"], -0.03, places=5)

    def test_startup_warmup_cancels_crash_entry_orders_before_public_kline_fetch(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            pub.fetch_closed_1m_klines = lambda *a, **kw: (_ for _ in ()).throw(OSError("public kline outage"))  # type: ignore[method-assign]
            priv = _FakePrivateClient(equity=96.5)
            priv.open_orders.append(
                {
                    "orderId": "crash-ent-1",
                    "symbol": "SOLUSDT",
                    "side": "Buy",
                    "qty": "4.0",
                    "leavesQty": "4.0",
                    "price": "9.82",
                    "reduceOnly": False,
                    "orderLinkId": f"{ENTRY_LINK_PREFIX}SOLUSDT-crash",
                }
            )
            env = sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                max_nav_usd=200.0,
                max_order_usd=55.0,
                max_concurrent=3,
                daily_new_entry_halt_usd=5.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )
            runner = DeepWickRunner(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                mode=ExecutionMode.LIVE_SMALL,
                state_dir=Path(td),
                public_client=pub,
                private_client=priv,  # type: ignore[arg-type]
                envelope=env,
            )
            with self.assertRaises(OSError):
                runner.warmup_sync()
            # Crash-leftover entry order MUST already have been cancelled BEFORE public klines failed!
            self.assertIn(True, priv.cancel_all_calls)
            self.assertEqual(len(priv.open_orders), 0)

    def test_wallet_equity_outage_blocks_entries_but_still_executes_ttl_exits(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]

            # Simulate persistent wallet-balance outage while TTL expires!
            priv.fetch_wallet_equity = lambda: (_ for _ in ()).throw(OSError("wallet-balance 503"))  # type: ignore[method-assign]
            t_ttl = pos.deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t_ttl)
            runner.engine.update_ticker("ADAUSDT", 9.87, 9.88, 9.875, t_ttl)
            runner._reconcile_live_sync(t_ttl)
            # TTL IOC exit MUST still execute, while _reconcile_healthy stays False blocking new entries!
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertEqual(priv.placed_ioc[0]["symbol"], "SOLUSDT")
            self.assertFalse(runner._reconcile_healthy)
            asyncio.run(runner._maybe_arm_entry("ADAUSDT", t_ttl))
            self.assertEqual(len([o for o in priv.placed_post_only if o["symbol"] == "ADAUSDT"]), 0)

    def test_tp_partial_fill_during_exit_cancel_is_accounted_at_tp_price(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 9.995, 10.005, 10.0, t0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)
            pos = runner.state.open_positions["SOLUSDT"]
            tp_oid = pos.tp_order_id
            assert tp_oid is not None

            # Simulate TP partially filling 2.0 @ 10.18 right before TTL cancels TP (ex_positions still showed 4.0)!
            priv.order_statuses[tp_oid] = ("Cancelled", 2.0, 10.18)
            t_ttl = pos.deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 9.995, 10.005, 10.0, t_ttl)
            runner._reconcile_live_sync(t_ttl)
            # IOC MUST only sell remaining 2.0 (at 9.995), NOT all 4.0!
            self.assertEqual(len(priv.placed_ioc), 1)
            self.assertAlmostEqual(priv.placed_ioc[0]["qty"], 2.0, places=6)

            priv.positions.pop("SOLUSDT")
            runner._reconcile_live_sync(t_ttl + 2_000)
            # Exact exit notional = 2*10.18 + 2*9.995 = 20.36 + 19.99 = 40.35 -> volume = 40.0 + 40.35 = 80.35!
            self.assertEqual(runner.state.total_trades, 1)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 80.35, places=4)

    def test_shadow_emergency_pause_flattens_open_positions(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            runner = DeepWickRunner(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                mode=ExecutionMode.SHADOW,
                state_dir=Path(td),
                public_client=pub,
            )
            runner.warmup_sync()
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.day_start_equity_usd = 96.5
            runner.state.peak_equity_usd = 96.5
            runner.state.equity_usd = 75.0  # Breaches -$15 daily loss & 22% DD emergency halt!
            runner.engine.update_ticker("SOLUSDT", 9.90, 9.91, 9.90, t0)
            runner.state.open_positions["SOLUSDT"] = runner.engine.build_open_position("SOLUSDT", 4.0, 10.0, t0)

            runner._reconcile_shadow_sync(t0)
            self.assertTrue(runner.state.emergency_paused)
            self.assertEqual(runner.state.open_positions, {})
            self.assertEqual(runner.state.total_trades, 1)
            self.assertGreater(runner.state.cumulative_volume_usd, 70.0)

    def test_shadow_mtm_unrealized_pnl_triggers_daily_halt_without_double_counting(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            runner = DeepWickRunner(
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                mode=ExecutionMode.SHADOW,
                state_dir=Path(td),
                public_client=pub,
            )
            runner.warmup_sync()
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.day_start_equity_usd = 96.5
            runner.state.peak_equity_usd = 96.5
            runner.state.equity_usd = 96.5
            runner.state.open_positions["SOLUSDT"] = runner.engine.build_open_position("SOLUSDT", 4.5, 10.0, t0)
            runner.state.open_positions["ADAUSDT"] = runner.engine.build_open_position("ADAUSDT", 4.5, 10.0, t0)
            # Both drop -7% (to 9.3, above -8% SL): unrealized PnL = -6.30 -> MTM equity = 90.20 <= 91.50!
            runner.engine.update_ticker("SOLUSDT", 9.30, 9.31, 9.30, t0)
            runner.engine.update_ticker("ADAUSDT", 9.30, 9.31, 9.30, t0)
            runner._reconcile_shadow_sync(t0)
            self.assertAlmostEqual(runner.state.equity_usd, 90.20, places=4)
            self.assertTrue(runner.state.day_new_entry_halted)
            self.assertFalse(runner.state.emergency_paused)

            # Second reconcile at same prices must NOT double-subtract unrealized PnL!
            runner._reconcile_shadow_sync(t0 + 2_000)
            self.assertAlmostEqual(runner.state.equity_usd, 90.20, places=4)
            self.assertAlmostEqual(runner.state.shadow_cash_balance_usd, 96.50, places=4)

            # Both recover and hit TP (10.18): final equity = 96.50 + realized net (zero double-count)!
            runner.engine.update_ticker("SOLUSDT", 10.18, 10.19, 10.19, t0 + 4_000)
            runner.engine.update_ticker("ADAUSDT", 10.18, 10.19, 10.19, t0 + 4_000)
            runner._reconcile_shadow_sync(t0 + 4_000)
            self.assertEqual(runner.state.open_positions, {})
            expected_net = 2.0 * (4.5 * 0.18 - 4.5 * 10.0 * 0.0004)
            self.assertAlmostEqual(runner.state.equity_usd, 96.50 + expected_net, places=4)

    def test_startup_below_min_nav_still_cancels_crash_entries_and_blocks_new_entries(self):
        with tempfile.TemporaryDirectory() as td:
            spec = spec_for_profile(StrategyProfile.DEEP_WICK_180_MICRO)
            all_syms = (spec.market_ref_symbol,) + spec.universe
            insts = _make_instruments(all_syms)
            tickers = {
                s: (99.95, 100.05, 100.0) if s == MARKET_REF_SYMBOL else (9.995, 10.005, 10.0)
                for s in all_syms
            }
            pub = _FakePublicClient(insts, tickers)
            env = sign_envelope(
                account_id="226708813",
                profile=StrategyProfile.DEEP_WICK_180_MICRO,
                max_nav_usd=200.0,
                max_order_usd=55.0,
                max_concurrent=3,
                daily_new_entry_halt_usd=5.0,
                max_slippage_bps=35.0,
                valid_days=30,
                hmac_secret=TEST_HMAC,
            )
            old_env = {k: os.environ.get(k) for k in ("BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY")}
            os.environ["BYBIT_API_KEY"] = "test-key"
            os.environ["BYBIT_API_SECRET"] = "test-secret"
            os.environ["MONDAY_ENVELOPE_HMAC_KEY"] = TEST_HMAC
            try:
                real_priv = BybitV5PrivateClient(
                    envelope=env,
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    spec=spec,
                    confirm_live_small=True,
                )
                cancelled_calls: List[bool] = []
                real_priv.fetch_authenticated_account_id = lambda: "226708813"  # type: ignore[method-assign]
                real_priv.verify_one_way_mode = lambda probe_symbol="BTCUSDT": None  # type: ignore[method-assign]
                # Equity dropped to $49 (< $50 min_nav_usd)!
                real_priv.fetch_wallet_equity = lambda: (49.0, 49.0)  # type: ignore[method-assign]

                def rec_cancel_all(*, entry_only: bool = False) -> int:
                    cancelled_calls.append(entry_only)
                    return 1

                real_priv.cancel_all_open_orders = rec_cancel_all  # type: ignore[method-assign]
                placed: List[str] = []
                real_priv.place_post_only_limit = lambda **kw: (placed.append(kw["symbol"]) or "o1", "New")  # type: ignore[method-assign]

                runner = DeepWickRunner(
                    profile=StrategyProfile.DEEP_WICK_180_MICRO,
                    mode=ExecutionMode.LIVE_SMALL,
                    state_dir=Path(td),
                    public_client=pub,
                    private_client=real_priv,
                    envelope=env,
                )
                # Startup MUST succeed (not throw EnvelopeError!) and cancel crash-leftover entry orders!
                runner.warmup_sync()
                self.assertIn(True, cancelled_calls)
                assert runner.engine is not None
                t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
                runner.state.ws_last_msg_ms = t0
                runner.engine.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)
                # New entry MUST STILL be blocked because equity $49 < $50 min_nav_usd!
                asyncio.run(runner._maybe_arm_entry("SOLUSDT", t0))
                self.assertEqual(len(placed), 0)
            finally:
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

    def test_per_symbol_ticker_refresh_failure_does_not_block_other_position_exits(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("ADAUSDT", 10.0, 10.01, 10.0, t0)
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["ADAUSDT"] = (4.0, 10.0, 10.0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)

            # Both hit TTL; ADA ticker is STALE and public REST raises OSError, while SOL ticker is FRESH!
            t_ttl = runner.state.open_positions["SOLUSDT"].deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("ADAUSDT", 10.0, 10.01, 10.0, t_ttl - 60_000)  # stale!
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t_ttl)           # fresh!
            runner.public_client.fetch_tickers = lambda syms: (_ for _ in ()).throw(OSError("public ticker timeout"))  # type: ignore[method-assign]

            runner._reconcile_live_sync(t_ttl)
            # SOL MUST still execute its TTL IOC exit even though ADA failed, while reconcile_healthy stays False!
            self.assertFalse(runner._reconcile_healthy)
            sol_iocs = [o for o in priv.placed_ioc if o["symbol"] == "SOLUSDT"]
            self.assertEqual(len(sol_iocs), 1)
            self.assertAlmostEqual(sol_iocs[0]["qty"], 4.0, places=4)

    def test_emergency_flatten_adopts_position_filled_during_cancel_and_accounts_trade(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            orig_cancel_all = priv.cancel_all_open_orders
            orig_ioc = priv.place_ioc_reduce_only

            def cancel_with_mid_fill(*, entry_only: bool = False) -> int:
                n = orig_cancel_all(entry_only=entry_only)
                # Entry fills RIGHT as emergency cancel runs!
                if not entry_only:
                    priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
                return n

            def closing_ioc(**kwargs):
                res = orig_ioc(**kwargs)
                priv.positions.pop(kwargs["symbol"], None)
                return res

            priv.cancel_all_open_orders = cancel_with_mid_fill  # type: ignore[method-assign]
            priv.place_ioc_reduce_only = closing_ioc  # type: ignore[method-assign]
            priv.equity = 75.0
            runner._reconcile_live_sync(t0)
            self.assertTrue(runner.state.emergency_paused)
            self.assertEqual(runner.state.open_positions, {})
            self.assertEqual(runner.state.total_trades, 1)
            self.assertAlmostEqual(runner.state.cumulative_volume_usd, 80.0, places=4)

    def test_closed_position_status_error_does_not_block_other_position_exits(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0
            runner.engine.update_ticker("ADAUSDT", 10.0, 10.01, 10.0, t0)
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t0)
            priv.positions["ADAUSDT"] = (4.0, 10.0, 10.0)
            priv.positions["SOLUSDT"] = (4.0, 10.0, 10.0)
            runner._reconcile_live_sync(t0)

            # ADA closes on exchange, but its order-status query keeps throwing OSError;
            # meanwhile SOL hits TTL with a fresh quote!
            priv.positions.pop("ADAUSDT")
            ada_tp_oid = runner.state.open_positions["ADAUSDT"].tp_order_id
            assert ada_tp_oid is not None
            orig_fetch = priv.fetch_order_status

            def failing_ada_status(sym: str, oid: str):
                if sym == "ADAUSDT":
                    raise OSError("ADA order-status endpoint 503")
                return orig_fetch(sym, oid)

            priv.fetch_order_status = failing_ada_status  # type: ignore[method-assign]
            t_ttl = runner.state.open_positions["SOLUSDT"].deadline_ms + 1_000
            runner.state.ws_last_msg_ms = t_ttl
            runner.engine.update_ticker("SOLUSDT", 10.0, 10.01, 10.0, t_ttl)
            runner._reconcile_live_sync(t_ttl)

            # ADA stays preserved for retry, _reconcile_healthy=False blocks new entries,
            # AND SOL STILL executes its TTL IOC exit immediately!
            self.assertFalse(runner._reconcile_healthy)
            self.assertIn("ADAUSDT", runner.state.open_positions)
            sol_iocs = [o for o in priv.placed_ioc if o["symbol"] == "SOLUSDT"]
            self.assertEqual(len(sol_iocs), 1)
            self.assertAlmostEqual(sol_iocs[0]["qty"], 4.0, places=4)

    def test_non_triggering_ticker_skips_systemic_cb_scan_but_triggering_tick_enforces_cb(self):
        with tempfile.TemporaryDirectory() as td:
            runner, _, _ = self._make_live_runner(td)
            assert runner.engine is not None
            eng = runner.engine
            t0 = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = t0

            cb_calls = 0
            warm_calls = 0
            orig_cb = eng.evaluate_systemic_cb
            orig_warm = eng.is_warmed_up

            def counted_cb(now_ms: int):
                nonlocal cb_calls
                cb_calls += 1
                return orig_cb(now_ms)

            def counted_warm(now_ms=None):
                nonlocal warm_calls
                warm_calls += 1
                return orig_warm(now_ms)

            eng.evaluate_systemic_cb = counted_cb  # type: ignore[method-assign]
            eng.is_warmed_up = counted_warm  # type: ignore[method-assign]

            # 1. Non-triggering tick (-10 bp < 105 bp): MUST return None in O(1) with ZERO bar scans!
            eng.update_ticker("SOLUSDT", 9.985, 9.995, 9.99, t0)
            self.assertFalse(eng.is_entry_price_trigger_hot("SOLUSDT", t0))
            self.assertIsNone(eng.evaluate_entry_candidate("SOLUSDT", t0))
            self.assertEqual(cb_calls, 0)
            self.assertEqual(warm_calls, 0)

            # 2. Triggering tick (-125 bp >= 105 bp): MUST run full warmup + systemic CB check!
            eng.update_ticker("SOLUSDT", 9.87, 9.88, 9.875, t0)
            self.assertTrue(eng.is_entry_price_trigger_hot("SOLUSDT", t0))
            intent = eng.evaluate_entry_candidate("SOLUSDT", t0)
            self.assertIsNotNone(intent)
            self.assertEqual(cb_calls, 1)
            self.assertGreaterEqual(warm_calls, 1)

            # 3. If BTC crashed >150 bp in 15m, triggering tick MUST still be blocked by systemic CB!
            btc_bars = list(eng.bars["BTCUSDT"])
            last_btc = btc_bars[-1]
            btc_bars[-1] = Bar1m(
                last_btc.ts_ms, last_btc.open, last_btc.high, last_btc.close * 0.975, last_btc.close * 0.980
            )
            eng.bars["BTCUSDT"].clear()
            eng.bars["BTCUSDT"].extend(btc_bars)
            self.assertIsNone(eng.evaluate_entry_candidate("SOLUSDT", t0))
            self.assertEqual(cb_calls, 2)

    def test_ws_ticker_fast_path_skips_arm_when_flat_and_arms_on_wick(self):
        with tempfile.TemporaryDirectory() as td:
            runner, priv, _ = self._make_live_runner(td)
            assert runner.engine is not None
            now_ms = int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            runner.state.ws_last_msg_ms = now_ms
            runner.state.last_reconcile_ms = now_ms
            runner._reconcile_healthy = True

            arm_calls: List[str] = []
            orig_arm = runner._maybe_arm_entry

            async def counted_arm(sym: str, ts_ms: int):
                arm_calls.append(sym)
                await orig_arm(sym, ts_ms)

            runner._maybe_arm_entry = counted_arm  # type: ignore[method-assign]

            async def _run():
                # Non-triggering SOL tick, BTC tick, and funding-only delta MUST NOT invoke _maybe_arm_entry
                await runner._handle_ws_message(
                    json.dumps({"topic": "tickers.SOLUSDT", "data": {"bid1Price": "9.99", "ask1Price": "10.00", "lastPrice": "9.995"}})
                )
                await runner._handle_ws_message(
                    json.dumps({"topic": "tickers.BTCUSDT", "data": {"bid1Price": "99990", "ask1Price": "100000", "lastPrice": "99995"}})
                )
                await runner._handle_ws_message(
                    json.dumps({"topic": "tickers.SOLUSDT", "data": {"fundingRate": "0.0001"}})
                )
                self.assertEqual(arm_calls, [])
                self.assertEqual(len(priv.placed_post_only), 0)

                # Triggering -125 bp wick tick MUST invoke _maybe_arm_entry and place PostOnly Buy!
                await runner._handle_ws_message(
                    json.dumps({"topic": "tickers.SOLUSDT", "data": {"bid1Price": "9.87", "ask1Price": "9.88", "lastPrice": "9.875"}})
                )

            asyncio.run(_run())
            self.assertEqual(arm_calls, ["SOLUSDT"])
            self.assertEqual(len(priv.placed_post_only), 1)
            self.assertEqual(priv.placed_post_only[0]["symbol"], "SOLUSDT")


class TestStdlibWebSocketClient(unittest.TestCase):
    def test_rfc6455_accept_key_normative_vector(self):
        # RFC 6455 Section 1.3 normative handshake vector
        self.assertEqual(
            rfc6455_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
        )

    def test_ws_rejects_disallowed_host_and_remote_plaintext(self):
        with self.assertRaises(WebSocketError):
            AsyncWebSocketClient("ws://stream.bybit.com/v5/public/linear")
        with self.assertRaises(WebSocketError):
            AsyncWebSocketClient(
                "wss://evil.example.com/ws", allowed_hosts=frozenset({"stream.bybit.com"})
            )

    def test_ws_loopback_handshake_ping_pong_and_fragmented_text(self):
        async def _run():
            received_from_client: List[str] = []
            pong_seen = False

            async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                nonlocal pong_seen
                raw = await reader.readuntil(b"\r\n\r\n")
                key = ""
                for ln in raw.decode("latin-1").split("\r\n"):
                    if ln.lower().startswith("sec-websocket-key:"):
                        key = ln.split(":", 1)[1].strip()
                acc = rfc6455_accept_key(key)
                writer.write(
                    f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n".encode()
                )
                await writer.drain()

                # Read 1 masked text frame from client
                b1, b2 = await reader.readexactly(2)
                ln = b2 & 0x7F
                mask = await reader.readexactly(4)
                payload = await reader.readexactly(ln)
                txt = bytes(b ^ mask[i & 3] for i, b in enumerate(payload)).decode()
                received_from_client.append(txt)

                # Send a Ping frame, then a 2-fragment text message!
                writer.write(bytes([0x89, 4]) + b"ping")
                p1, p2 = b'{"topic":"tickers.SOLUSDT",', b'"data":{"lastPrice":"9.85"}}'
                writer.write(bytes([0x01, len(p1)]) + p1)
                writer.write(bytes([0x80, len(p2)]) + p2)
                await writer.drain()

                # Verify client replied with masked Pong frame!
                pb1, pb2 = await reader.readexactly(2)
                pln = pb2 & 0x7F
                pmask = await reader.readexactly(4)
                pp = await reader.readexactly(pln)
                if (pb1 & 0x0F) == 0xA and bytes(b ^ pmask[i & 3] for i, b in enumerate(pp)) == b"ping":
                    pong_seen = True
                writer.close()
                await writer.wait_closed()

            server = await asyncio.start_server(handle, "127.0.0.1", 0)
            port = server.sockets[0].getsockname()[1]
            try:
                cli = AsyncWebSocketClient(f"ws://127.0.0.1:{port}/ws")
                await cli.connect()
                await cli.send_text('{"op":"subscribe"}')
                msg = await cli.recv_text(timeout=3.0)
                await cli.close()
            finally:
                server.close()
                await server.wait_closed()
            return received_from_client, msg, pong_seen

        rec, msg, pong = asyncio.run(_run())
        self.assertEqual(rec, ['{"op":"subscribe"}'])
        self.assertEqual(json.loads(msg)["topic"], "tickers.SOLUSDT")
        self.assertTrue(pong)

    def test_ws_abrupt_tcp_eof_raises_websocket_error(self):
        async def _run():
            async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                raw = await reader.readuntil(b"\r\n\r\n")
                key = ""
                for ln in raw.decode("latin-1").split("\r\n"):
                    if ln.lower().startswith("sec-websocket-key:"):
                        key = ln.split(":", 1)[1].strip()
                acc = rfc6455_accept_key(key)
                writer.write(
                    f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n".encode()
                )
                await writer.drain()
                # Close TCP immediately without a Close frame -> triggers IncompleteReadError -> WebSocketError!
                writer.close()
                await writer.wait_closed()

            server = await asyncio.start_server(handle, "127.0.0.1", 0)
            port = server.sockets[0].getsockname()[1]
            try:
                cli = AsyncWebSocketClient(f"ws://127.0.0.1:{port}/ws")
                await cli.connect()
                with self.assertRaises(WebSocketError):
                    await cli.recv_text(timeout=2.0)
                await cli.close()
            finally:
                server.close()
                await server.wait_closed()

        asyncio.run(_run())

    def test_ws_timeout_between_fragments_and_mid_frame_preserves_parser_state(self):
        async def _run():
            async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                raw = await reader.readuntil(b"\r\n\r\n")
                key = ""
                for ln in raw.decode("latin-1").split("\r\n"):
                    if ln.lower().startswith("sec-websocket-key:"):
                        key = ln.split(":", 1)[1].strip()
                acc = rfc6455_accept_key(key)
                writer.write(
                    f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n".encode()
                )
                await writer.drain()
                # Send fragment 1 (fin=0), pause past client timeout, then send fragment 2 header + partial payload,
                # pause again past timeout, then send final payload bytes!
                p1 = b'{"topic":"tickers.SOLUSDT",'
                p2 = b'"data":{"lastPrice":"9.85"}}'
                writer.write(bytes([0x01, len(p1)]) + p1)
                await writer.drain()
                await asyncio.sleep(0.12)
                frag2 = bytes([0x80, len(p2)]) + p2
                writer.write(frag2[:5])
                await writer.drain()
                await asyncio.sleep(0.12)
                writer.write(frag2[5:])
                await writer.drain()
                await asyncio.sleep(0.1)
                writer.close()
                await writer.wait_closed()

            server = await asyncio.start_server(handle, "127.0.0.1", 0)
            port = server.sockets[0].getsockname()[1]
            try:
                cli = AsyncWebSocketClient(f"ws://127.0.0.1:{port}/ws")
                await cli.connect()
                with self.assertRaises(asyncio.TimeoutError):
                    await cli.recv_text(timeout=0.04)
                with self.assertRaises(asyncio.TimeoutError):
                    await cli.recv_text(timeout=0.04)
                msg = await cli.recv_text(timeout=1.0)
                await cli.close()
            finally:
                server.close()
                await server.wait_closed()
            return msg

        msg = asyncio.run(_run())
        self.assertEqual(json.loads(msg)["topic"], "tickers.SOLUSDT")
        self.assertEqual(json.loads(msg)["data"]["lastPrice"], "9.85")


if __name__ == "__main__":
    unittest.main()
