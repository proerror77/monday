"""Comprehensive pure-stdlib unit tests for Engine 3A demon_oi_breakout."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import os
import tempfile
import unittest

from python.demon_oi_breakout.bybit_exec import BybitV5LiveSmallBroker
from python.demon_oi_breakout.market_data import (
    FOUR_H_MS,
    InstrumentMeta,
    ScanMarketSnapshot,
    compute_last_closed_4h_bar_open_ms,
)
from python.demon_oi_breakout.risk import (
    ExecutionMode,
    LiveSmallEnvelope,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from python.demon_oi_breakout.runner import run_monitor_cycle, run_scan_cycle
from python.demon_oi_breakout.signals import Bar4hSeries, compute_ema, evaluate_4h_breakout_scan
from python.demon_oi_breakout.spec import (
    SPEC_VERSION,
    StrategyProfile,
    is_eligible_altcoin_symbol,
    is_pure_crypto_symbol,
    spec_sha256,
)


def _make_btc_series(last_bar_ms: int, n_bars: int = 150, bull: bool = True) -> Bar4hSeries:
    grid = tuple(last_bar_ms - (n_bars - 1 - i) * FOUR_H_MS for i in range(n_bars))
    closes = []
    px = 90_000.0
    for i in range(n_bars):
        if bull:
            px = 90_000.0 + i * 50.0
        else:
            px = 100_000.0 - i * 80.0
        closes.append(px)
    highs = tuple(c * 1.005 for c in closes)
    lows = tuple(c * 0.995 for c in closes)
    zeros = (0.0,) * n_bars
    return Bar4hSeries(
        symbol="BTCUSDT",
        bar_ts_ms=grid,
        high=highs,
        low=lows,
        close=tuple(closes),
        turnover_usd=(500_000_000.0,) * n_bars,
        oi_contracts=zeros,
        premium_close=zeros,
    )


def _make_alt_series(
    sym: str,
    last_bar_ms: int,
    n_bars: int = 96,
    *,
    breakout: bool = False,
    oi_chg_7d: float = 0.05,
    prem_24h_bps: float = 5.0,
    turn_24h_usd: float = 12_000_000.0,
    oi_usd: float = 4_000_000.0,
    base_price: float = 2.0,
) -> Bar4hSeries:
    grid = tuple(last_bar_ms - (n_bars - 1 - i) * FOUR_H_MS for i in range(n_bars))
    highs = [base_price * 1.02] * n_bars
    lows = [base_price * 0.98] * n_bars
    closes = [base_price] * n_bars
    if breakout:
        closes[-1] = base_price * 1.08
        highs[-1] = base_price * 1.09
    turn_bar = turn_24h_usd / 6.0
    turns = [turn_bar] * n_bars

    oi_now = oi_usd / closes[-1]
    oi_prev7 = oi_now / (1.0 + oi_chg_7d)
    ois = [oi_prev7] * n_bars
    ois[-1] = oi_now

    prem_val = prem_24h_bps / 10_000.0
    prems = [prem_val] * n_bars

    return Bar4hSeries(
        symbol=sym,
        bar_ts_ms=grid,
        high=tuple(highs),
        low=tuple(lows),
        close=tuple(closes),
        turnover_usd=tuple(turns),
        oi_contracts=tuple(ois),
        premium_close=tuple(prems),
    )


def _make_scan_snapshot(
    now_utc: datetime.datetime,
    *,
    btc_bull: bool = True,
    breakout_specs: dict[str, tuple[float, float]] | None = None,
    n_background: int = 30,
) -> ScanMarketSnapshot:
    last_bar_ms = compute_last_closed_4h_bar_open_ms(now_utc)
    btc = _make_btc_series(last_bar_ms, bull=btc_bull)
    alts: dict[str, Bar4hSeries] = {}
    bbo: dict[str, tuple[float, float]] = {}
    insts: dict[str, InstrumentMeta] = {}

    for i in range(n_background):
        sym = f"BG{i:03d}USDT"
        ds = _make_alt_series(sym, last_bar_ms, breakout=False, oi_chg_7d=0.05, prem_24h_bps=2.0)
        alts[sym] = ds
        px = ds.close[-1]
        bbo[sym] = (px * 0.9995, px * 1.0005)
        insts[sym] = InstrumentMeta(sym, sym, "Trading", "0.1", 0.1, 5.0, "0.0001")

    for sym, (oi_chg, prem_bps) in (breakout_specs or {}).items():
        ds = _make_alt_series(
            sym,
            last_bar_ms,
            breakout=True,
            oi_chg_7d=oi_chg,
            prem_24h_bps=prem_bps,
            base_price=5.0,
        )
        alts[sym] = ds
        px = ds.close[-1]
        bbo[sym] = (px * 0.9995, px * 1.0005)
        insts[sym] = InstrumentMeta(sym, sym, "Trading", "0.1", 0.1, 5.0, "0.0001")

    return ScanMarketSnapshot(
        fetched_at_utc=now_utc,
        last_closed_4h_bar_ms=last_bar_ms,
        btc_series=btc,
        alt_series_by_symbol=alts,
        live_bbo=bbo,
        instruments=insts,
    )


class TestDemonOiBreakout(unittest.TestCase):
    def setUp(self) -> None:
        self.now = datetime.datetime(2026, 12, 22, 12, 2, tzinfo=datetime.timezone.utc)

    def test_spec_hash_and_symbol_filters(self) -> None:
        h_v1 = spec_sha256(StrategyProfile.DEMON_OI_BREAKOUT_V1)
        h_m = spec_sha256(StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100)
        self.assertEqual(h_v1, spec_sha256(StrategyProfile.DEMON_OI_BREAKOUT_V1))
        self.assertNotEqual(h_v1, h_m)

        self.assertTrue(is_pure_crypto_symbol("BTCUSDT"))
        self.assertFalse(is_eligible_altcoin_symbol("BTCUSDT"))
        self.assertFalse(is_eligible_altcoin_symbol("ETHUSDT"))
        self.assertFalse(is_eligible_altcoin_symbol("XAUTUSDT"))
        self.assertFalse(is_eligible_altcoin_symbol("NVDAUSDT"))
        self.assertFalse(is_eligible_altcoin_symbol("AAPLSTOCKUSDT"))
        self.assertTrue(is_eligible_altcoin_symbol("RIVERUSDT"))

    def test_4h_closed_bar_causality_and_ema(self) -> None:
        # At 12:02 UTC, last closed 4h bar is 08:00..12:00 UTC (open_ms = 08:00 UTC)
        bar_ms = compute_last_closed_4h_bar_open_ms(self.now)
        expected = int(datetime.datetime(2026, 12, 22, 8, 0, tzinfo=datetime.timezone.utc).timestamp() * 1000)
        self.assertEqual(bar_ms, expected)
        self.assertAlmostEqual(compute_ema([100.0] * 120, 120) or 0.0, 100.0, places=6)

    def test_btc_ema20d_gate_and_e2b_filters_and_ranking(self) -> None:
        # 1) Bull BTC + 6 breakout candidates (1 fails OI < 30%, 1 fails prem > 0, 4 pass -> ranked by OI)
        snap = _make_scan_snapshot(
            self.now,
            btc_bull=True,
            breakout_specs={
                "DEMONAUSDT": (0.85, -4.0),  # pass #1
                "DEMONBUSDT": (0.45, -1.0),  # pass #3
                "DEMONCUSDT": (1.20, 0.0),   # pass #0 (highest 7d coin OI, prem == 0.0 OK)
                "DEMONDUSDT": (0.31, -8.0),  # pass #4
                "DEMONEUSDT": (0.60, -2.5),  # pass #2
                "LOWOIUSDT": (0.25, -5.0),   # fail: 7d coin OI < +30%
                "HIGHPREMUSDT": (0.90, 1.5), # fail: 24h prem > 0 bps (perp-led)
            },
        )
        ev = evaluate_4h_breakout_scan(
            snap.btc_series,
            snap.alt_series_by_symbol,
            StrategyProfile.DEMON_OI_BREAKOUT_V1,
            expected_bar_ts_ms=snap.last_closed_4h_bar_ms,
        )
        self.assertTrue(ev.btc_regime_ok)
        self.assertEqual(
            [c.symbol for c in ev.candidates],
            ["DEMONCUSDT", "DEMONAUSDT", "DEMONEUSDT", "DEMONBUSDT", "DEMONDUSDT"],
        )

        # 2) Bear BTC (< 20d EMA) blocks all breakout candidates cleanly
        bear_snap = _make_scan_snapshot(
            self.now,
            btc_bull=False,
            breakout_specs={"DEMONCUSDT": (1.20, -5.0)},
        )
        ev_bear = evaluate_4h_breakout_scan(
            bear_snap.btc_series,
            bear_snap.alt_series_by_symbol,
            StrategyProfile.DEMON_OI_BREAKOUT_V1,
            expected_bar_ts_ms=bear_snap.last_closed_4h_bar_ms,
        )
        self.assertFalse(ev_bear.btc_regime_ok)
        self.assertEqual(len(ev_bear.candidates), 0)

    def test_scan_slot_cap_idempotency_monitor_exits_and_cooldown(self) -> None:
        prof = StrategyProfile.DEMON_OI_BREAKOUT_V1
        snap = _make_scan_snapshot(
            self.now,
            btc_bull=True,
            breakout_specs={
                "DEMON1USDT": (1.10, -5.0),
                "DEMON2USDT": (0.90, -4.0),
                "DEMON3USDT": (0.70, -3.0),
                "DEMON4USDT": (0.50, -2.0),
                "DEMON5USDT": (0.40, -1.0),  # 5th candidate blocked by max_slots=4
            },
        )
        with tempfile.TemporaryDirectory() as td:
            # 1) Cold-start scan opens top 4 slots (12.5% each = 50% gross)
            r1 = run_scan_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap,
                now_utc=self.now,
            )
            self.assertEqual(r1["event"], "scan_completed")
            self.assertEqual(r1["entries_opened"], 4)
            self.assertEqual(
                r1["open_symbols"],
                ["DEMON1USDT", "DEMON2USDT", "DEMON3USDT", "DEMON4USDT"],
            )

            # 2) Re-running on same 4h bar is strictly idempotent
            r_dup = run_scan_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap,
                now_utc=self.now + datetime.timedelta(minutes=5),
            )
            self.assertEqual(r_dup["event"], "scan_skipped_idempotent")

            # 3) Monitor:
            #    - DEMON1 rallies +60% then pulls back -22% from peak -> trailing_stop_20pct!
            #    - DEMON2 drops -12% from entry -> hard_sl_10pct!
            #    - DEMON3 & DEMON4 hold steady (with funding settlement)
            with open(os.path.join(td, "state.json"), "r", encoding="utf-8") as f:
                st = RuntimeState.from_dict(json.load(f))
            e1 = st.positions["DEMON1USDT"].entry_price
            e2 = st.positions["DEMON2USDT"].entry_price
            e3 = st.positions["DEMON3USDT"].entry_price
            e4 = st.positions["DEMON4USDT"].entry_price

            # First pump DEMON1 peak to +60% via 1h high
            t_mon1 = self.now + datetime.timedelta(hours=2)
            mon1 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={
                    "DEMON1USDT": (e1 * 1.55, e1 * 1.56),
                    "DEMON2USDT": (e2 * 0.87, e2 * 0.88),  # -12.5% -> hard SL!
                    "DEMON3USDT": (e3 * 1.05, e3 * 1.06),
                    "DEMON4USDT": (e4 * 1.02, e4 * 1.03),
                },
                high_low_by_symbol={
                    "DEMON1USDT": (e1 * 1.60, e1 * 1.40),
                    "DEMON2USDT": (e2 * 1.00, e2 * 0.86),
                    "DEMON3USDT": (e3 * 1.06, e3 * 1.00),
                    "DEMON4USDT": (e4 * 1.03, e4 * 1.00),
                },
                funding_by_symbol={
                    "DEMON1USDT": 0.0001,
                    "DEMON2USDT": 0.0001,
                    "DEMON3USDT": -0.0005,  # negative funding -> long RECEIVES funding!
                    "DEMON4USDT": 0.0001,
                },
                now_utc=t_mon1,
            )
            self.assertEqual(mon1["exits_count"], 1)
            self.assertEqual(mon1["exits"][0]["symbol"], "DEMON2USDT")
            self.assertEqual(mon1["exits"][0]["reason"], "hard_sl_10pct")
            self.assertEqual(mon1["open_positions_count"], 3)

            # Next pull DEMON1 down -22% from its 1.60*e1 peak (to 1.24*e1) -> trailing_stop_20pct in profit!
            t_mon2 = self.now + datetime.timedelta(hours=6)
            mon2 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={
                    "DEMON1USDT": (e1 * 1.24, e1 * 1.25),
                    "DEMON3USDT": (e3 * 1.10, e3 * 1.11),
                    "DEMON4USDT": (e4 * 1.04, e4 * 1.05),
                },
                high_low_by_symbol={},
                funding_by_symbol={},
                now_utc=t_mon2,
            )
            self.assertEqual(mon2["exits_count"], 1)
            self.assertEqual(mon2["exits"][0]["symbol"], "DEMON1USDT")
            self.assertEqual(mon2["exits"][0]["reason"], "trailing_stop_20pct")
            self.assertGreater(mon2["exits"][0]["realized_pnl_usd"], 0.0)

            # Next scan 4h later: DEMON1 & DEMON2 are in 24h cooldown and MUST NOT re-enter;
            # DEMON5 (previously blocked by slot cap) CAN now enter!
            t_scan2 = self.now + datetime.timedelta(hours=8)
            snap2 = _make_scan_snapshot(
                t_scan2,
                btc_bull=True,
                breakout_specs={
                    "DEMON1USDT": (1.50, -5.0),  # in 24h cooldown -> blocked!
                    "DEMON2USDT": (1.40, -5.0),  # in 24h cooldown -> blocked!
                    "DEMON5USDT": (0.45, -2.0),  # eligible -> opens!
                },
            )
            r2 = run_scan_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                initial_nav_usd=5000.0,
                snapshot=snap2,
                now_utc=t_scan2,
            )
            self.assertEqual(r2["entries_opened"], 1)
            self.assertEqual(r2["fills"][0]["symbol"], "DEMON5USDT")

            # After 168h, DEMON3 & DEMON4 hit max_hold_168h TTL exit
            t_ttl = self.now + datetime.timedelta(hours=169)
            mon_ttl = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.SHADOW,
                profile=prof,
                live_bbo={
                    "DEMON3USDT": (e3 * 1.12, e3 * 1.13),
                    "DEMON4USDT": (e4 * 1.05, e4 * 1.06),
                    "DEMON5USDT": (5.50, 5.51),
                },
                high_low_by_symbol={},
                funding_by_symbol={},
                now_utc=t_ttl,
            )
            reasons = {e["symbol"]: e["reason"] for e in mon_ttl["exits"]}
            self.assertEqual(reasons.get("DEMON3USDT"), "max_hold_168h")
            self.assertEqual(reasons.get("DEMON4USDT"), "max_hold_168h")
            self.assertEqual(mon_ttl["open_symbols"], ["DEMON5USDT"])

    def test_live_small_envelope_fail_closed_gates(self) -> None:
        prof = StrategyProfile.DEMON_OI_BREAKOUT_V1
        secret = hashlib.sha256(b"demon-oi-unit-test-hmac-key").hexdigest()
        base = dict(
            envelope_id="env-e3a-test-1",
            mode=ExecutionMode.LIVE_SMALL.value,
            venue="bybit",
            account_id="uid-e3a-01",
            profile=prof.value,
            spec_version=SPEC_VERSION,
            spec_sha256=spec_sha256(prof),
            expires_at_utc=(self.now + datetime.timedelta(days=7)).isoformat(),
            max_nav_usd=2000.0,
            max_gross_leverage=0.50,
            max_single_coin_weight=0.15,
            max_order_usd=300.0,
            max_slippage_bps=40.0,
            hmac_sha256=None,
        )
        unsigned = LiveSmallEnvelope(**base)  # type: ignore[arg-type]
        sig = hmac.new(secret.encode("utf-8"), unsigned.canonical_payload_bytes(), hashlib.sha256).hexdigest()
        signed = LiveSmallEnvelope(**{**base, "hmac_sha256": sig})  # type: ignore[arg-type]

        # Valid passes
        g_ok = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=signed, confirm_live_small=True, hmac_secret=secret)
        g_ok.validate_activation(self.now, 1500.0, authenticated_account_id="uid-e3a-01")

        # Missing confirm flag -> rejected
        g_no_conf = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=signed, confirm_live_small=False, hmac_secret=secret)
        with self.assertRaises(RiskRejectionError):
            g_no_conf.validate_activation(self.now, 1500.0)

        # Unsigned -> rejected
        g_uns = RiskGuard(ExecutionMode.LIVE_SMALL, prof, envelope=unsigned, confirm_live_small=True, hmac_secret=secret)
        with self.assertRaises(RiskRejectionError):
            g_uns.validate_activation(self.now, 1500.0)

        # Wrong account_id -> rejected
        with self.assertRaises(RiskRejectionError):
            g_ok.validate_activation(self.now, 1500.0, authenticated_account_id="uid-wrong")

        # Shadow mode can NEVER instantiate live broker
        g_shadow = RiskGuard(ExecutionMode.SHADOW, prof)
        with self.assertRaises(RiskRejectionError):
            BybitV5LiveSmallBroker(g_shadow)

    def test_chronological_1h_trailing_stop_and_latched_live_exit_and_order_slicing(self) -> None:
        from unittest import mock
        from python.demon_oi_breakout.risk import OpenPosition, evaluate_position_exit
        from python.demon_oi_breakout.spec import params_for_profile

        prof = StrategyProfile.DEMON_OI_BREAKOUT_V1
        params = params_for_profile(prof)
        # 1) Chronological 1h bar check: bar 1 low=100 high=105, bar 2 low=145 high=150, live=149.
        #    MUST NOT falsely stop out against future peak 150!
        pos = OpenPosition(
            symbol="CHRONOUSDT",
            bybit_symbol="CHRONOUSDT",
            qty=10.0,
            entry_price=100.0,
            peak_price=100.0,
            sl_price=90.0,
            last_mark_price=100.0,
            opened_at_ms=0,
            deadline_ms=168 * 3_600_000,
            last_peak_check_ms=3_600_000,
            last_funding_settled_ms=0,
        )
        new_peak, trig = evaluate_position_exit(
            pos,
            bars_1h=[(3_600_000, 105.0, 100.0), (7_200_000, 150.0, 145.0)],
            live_mid=149.0,
            now_ms=10_000_000,
            params=params,
        )
        self.assertIsNone(trig)
        self.assertAlmostEqual(new_peak, 150.0, places=6)

        # 2) LiveSmall first-run equity baseline initialization (initial_nav=5000, live_eq=1000, max_nav=2000)
        #    + exit slicing <= max_order_usd + latched pending_exit_reason retry after partial IOC + real fill readback!
        secret = hashlib.sha256(b"demon-oi-live-review-fixture").hexdigest()
        base = dict(
            envelope_id="env-e3a-live-1",
            mode=ExecutionMode.LIVE_SMALL.value,
            venue="bybit",
            account_id="uid-e3a-99",
            profile=prof.value,
            spec_version=SPEC_VERSION,
            spec_sha256=spec_sha256(prof),
            expires_at_utc=(self.now + datetime.timedelta(days=7)).isoformat(),
            max_nav_usd=2000.0,
            max_gross_leverage=0.50,
            max_single_coin_weight=0.15,
            max_order_usd=200.0,
            max_slippage_bps=40.0,
            hmac_sha256=None,
        )
        unsigned = LiveSmallEnvelope(**base)  # type: ignore[arg-type]
        sig = hmac.new(secret.encode("utf-8"), unsigned.canonical_payload_bytes(), hashlib.sha256).hexdigest()
        env = LiveSmallEnvelope(**{**base, "hmac_sha256": sig})  # type: ignore[arg-type]
        env_vars = {"MONDAY_ENVELOPE_HMAC_KEY": secret, "BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}

        # Test first-run live_eq=1000 does NOT trigger false DD pause against default nav=5000,
        # and unmanaged exchange position rejects scan fail-closed!
        def fake_unmanaged(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-e3a-99"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "1000.0"}]}}
            if path == "/v5/position/list":
                return {"retCode": 0, "result": {"list": [{"symbol": "ROGUEUSDT", "side": "Buy", "size": "5", "positionIdx": 0, "avgPrice": "10", "markPrice": "10"}], "nextPageCursor": ""}}
            raise AssertionError(f"unexpected {method} {path}")

        snap = _make_scan_snapshot(self.now, btc_bull=False)
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_unmanaged
        ):
            with self.assertRaises(RiskRejectionError) as ctx:
                run_scan_cycle(
                    state_dir=td,
                    mode=ExecutionMode.LIVE_SMALL,
                    profile=prof,
                    initial_nav_usd=5000.0,
                    snapshot=snap,
                    envelope=env,
                    confirm_live_small=True,
                    now_utc=self.now,
                )
            self.assertIn("unmanaged", str(ctx.exception))

        # Test oversized exit ($500 position > $200 max_order_usd) slices into <= $200 chunks,
        # latches pending_exit_reason on partial fill, and retries even if price bounces above trail!
        created_exits: list[dict] = []
        live_rem_qty = [50.0]

        def fake_exit(method: str, path: str, body_or_query: str) -> dict:
            if path == "/v5/user/query-api":
                return {"retCode": 0, "result": {"userID": "uid-e3a-99"}}
            if path == "/v5/account/wallet-balance":
                return {"retCode": 0, "result": {"list": [{"totalEquity": "1500.0"}]}}
            if path == "/v5/position/list":
                if live_rem_qty[0] > 0.0:
                    return {"retCode": 0, "result": {"list": [{"symbol": "MOONUSDT", "side": "Buy", "size": str(live_rem_qty[0]), "positionIdx": 0, "avgPrice": "5.0", "markPrice": "10.0"}], "nextPageCursor": ""}}
                return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
            if path == "/v5/order/create":
                body = json.loads(body_or_query)
                created_exits.append(body)
                return {"retCode": 0, "result": {"orderId": f"ex-{len(created_exits)}"}}
            if path in ("/v5/order/realtime", "/v5/order/history"):
                # Simulate first pass filling 0 (IOC rejected/cancelled), second pass filling fully
                if len(created_exits) <= 3:
                    return {"retCode": 0, "result": {"list": [{"orderStatus": "Cancelled", "cumExecQty": "0", "avgPrice": "0", "cumExecFee": "0"}]}}
                live_rem_qty[0] = 0.0
                return {"retCode": 0, "result": {"list": [{"orderStatus": "Filled", "cumExecQty": "17.0", "avgPrice": "12.5", "cumExecFee": "0.1"}]}}
            raise AssertionError(f"unexpected {method} {path}")

        with tempfile.TemporaryDirectory() as td, mock.patch.dict(os.environ, env_vars), mock.patch.object(
            BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_exit
        ):
            st_init = RuntimeState(
                mode=ExecutionMode.LIVE_SMALL.value,
                profile=prof.value,
                equity_usd=1500.0,
                peak_equity_usd=1500.0,
                live_initialized=True,
                day_utc=self.now.strftime("%Y-%m-%d"),
                day_start_equity_usd=1500.0,
                positions={
                    "MOONUSDT": OpenPosition(
                        symbol="MOONUSDT",
                        bybit_symbol="MOONUSDT",
                        qty=50.0,
                        entry_price=5.0,
                        peak_price=15.0,
                        sl_price=4.5,
                        last_mark_price=11.5,
                        opened_at_ms=0,
                        deadline_ms=int((self.now + datetime.timedelta(days=5)).timestamp() * 1000),
                        last_peak_check_ms=3_600_000,
                        last_funding_settled_ms=0,
                    )
                },
            )
            with open(os.path.join(td, "state.json"), "w", encoding="utf-8") as f:
                json.dump(st_init.to_dict(), f)

            inst_moon = {"MOONUSDT": InstrumentMeta("MOONUSDT", "MOONUSDT", "Trading", "1", 1.0, 5.0, "0.01")}
            # Pass 1: price=11.5 <= 12.0 (trail from peak 15.0) -> 50 * 11.5 = $575 -> sliced into 3 orders <= $200!
            m1 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.LIVE_SMALL,
                profile=prof,
                live_bbo={"MOONUSDT": (11.49, 11.51)},
                instruments=inst_moon,
                bars_1h_by_symbol={},
                envelope=env,
                confirm_live_small=True,
                now_utc=self.now,
            )
            self.assertEqual(len(created_exits), 3)
            for b in created_exits:
                self.assertLessEqual(float(b["qty"]) * 11.51, 200.0 + 1e-6)
            self.assertEqual(m1["exits_count"], 0)  # real fill readback = 0!
            self.assertEqual(m1["pending_exit_symbols"], ["MOONUSDT"])

            # Pass 2: price bounces back ABOVE trail (12.50 > 12.0), YET latched pending_exit_reason MUST retry!
            m2 = run_monitor_cycle(
                state_dir=td,
                mode=ExecutionMode.LIVE_SMALL,
                profile=prof,
                live_bbo={"MOONUSDT": (12.49, 12.51)},
                instruments=inst_moon,
                bars_1h_by_symbol={},
                envelope=env,
                confirm_live_small=True,
                now_utc=self.now + datetime.timedelta(minutes=15),
            )
            self.assertGreater(m2["exits_count"], 0)
            self.assertEqual(m2["open_positions_count"], 0)

    def test_envelope_cli_sign_verify_and_readonly_preflight(self) -> None:
        from unittest import mock
        from python.demon_oi_breakout import envelope as env_mod

        secret = hashlib.sha256(b"demon-envelope-cli-fixture-key").hexdigest()
        with tempfile.TemporaryDirectory() as td:
            key_path = os.path.join(td, "hmac.key")
            env_path = os.path.join(td, "env.json")
            with open(key_path, "w", encoding="utf-8") as f:
                f.write(secret + "\n")
            os.chmod(key_path, 0o600)

            rc_sign = env_mod.main(
                [
                    "sign",
                    "--profile",
                    "demon_oi_breakout_micro_100",
                    "--account-id",
                    "uid-e3a-sub",
                    "--max-nav-usd",
                    "150",
                    "--max-order-usd",
                    "40",
                    "--ttl-days",
                    "14",
                    "--hmac-key-file",
                    key_path,
                    "--output",
                    env_path,
                ]
            )
            self.assertEqual(rc_sign, 0)

            rc_ver = env_mod.main(
                [
                    "verify",
                    "--envelope",
                    env_path,
                    "--nav-usd",
                    "100",
                    "--expected-account-id",
                    "uid-e3a-sub",
                    "--expected-profile",
                    "demon_oi_breakout_micro_100",
                    "--hmac-key-file",
                    key_path,
                ]
            )
            self.assertEqual(rc_ver, 0)

            # Overly open key file permissions (0644) MUST fail closed
            os.chmod(key_path, 0o644)
            with self.assertRaises(RiskRejectionError):
                env_mod.load_hmac_key(key_path)
            os.chmod(key_path, 0o600)

            # Strictly read-only preflight passes on flat One-Way subaccount, rejects Hedge Mode & wrong UID
            def fake_preflight(method: str, path: str, body_or_query: str) -> dict:
                if path == "/v5/user/query-api":
                    return {"retCode": 0, "result": {"userID": "uid-e3a-sub"}}
                if path == "/v5/account/wallet-balance":
                    return {"retCode": 0, "result": {"list": [{"totalEquity": "110.0"}]}}
                if path == "/v5/position/list":
                    if "symbol=BTCUSDT" in body_or_query:
                        return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                    return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
                if path == "/v5/order/realtime":
                    return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
                raise AssertionError(f"unexpected {method} {path}")

            env_vars = {"BYBIT_API_KEY": "k", "BYBIT_API_SECRET": "s"}
            with mock.patch.dict(os.environ, env_vars), mock.patch.object(
                BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_preflight
            ):
                res = env_mod.preflight_live_small_account(
                    env_path,
                    expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                    hmac_key_file=key_path,
                )
                self.assertEqual(res["event"], "live_small_preflight_ok")
                self.assertEqual(res["live_orders_submitted"], 0)
                self.assertTrue(res["one_way_mode_verified"])

            # Existing live position without state.json MUST fail even with allow_existing_positions=True;
            # existing tracked position WITH pending_exit_reason MUST be allowed to resume monitoring!
            from python.demon_oi_breakout.risk import OpenPosition

            def fake_preflight_open(method: str, path: str, body_or_query: str) -> dict:
                if path == "/v5/user/query-api":
                    return {"retCode": 0, "result": {"userID": "uid-e3a-sub"}}
                if path == "/v5/account/wallet-balance":
                    return {"retCode": 0, "result": {"list": [{"totalEquity": "110.0"}]}}
                if path == "/v5/position/list":
                    if "symbol=BTCUSDT" in body_or_query:
                        return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                    return {"retCode": 0, "result": {"list": [{"symbol": "RIVERUSDT", "side": "Buy", "size": "5", "positionIdx": 0, "avgPrice": "4.0", "markPrice": "4.5"}], "nextPageCursor": ""}}
                if path == "/v5/order/realtime":
                    return {"retCode": 0, "result": {"list": [], "nextPageCursor": ""}}
                raise AssertionError(f"unexpected {method} {path}")

            state_dir = os.path.join(td, "live_state")
            os.makedirs(state_dir, exist_ok=True)
            with mock.patch.dict(os.environ, env_vars), mock.patch.object(
                BybitV5LiveSmallBroker, "_signed_request", side_effect=fake_preflight_open
            ):
                # No state.json -> rejected fail-closed
                with self.assertRaises(RiskRejectionError):
                    env_mod.preflight_live_small_account(
                        env_path,
                        state_dir=state_dir,
                        expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                        allow_existing_positions=True,
                        hmac_key_file=key_path,
                    )

                # Tracked state.json with pending_exit_reason -> allowed with allow_existing_positions=True!
                st_resume = RuntimeState(
                    mode=ExecutionMode.LIVE_SMALL.value,
                    profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100.value,
                    equity_usd=110.0,
                    peak_equity_usd=110.0,
                    live_initialized=True,
                    positions={
                        "RIVERUSDT": OpenPosition(
                            symbol="RIVERUSDT",
                            bybit_symbol="RIVERUSDT",
                            qty=5.0,
                            entry_price=4.0,
                            peak_price=6.0,
                            sl_price=3.6,
                            last_mark_price=4.5,
                            opened_at_ms=0,
                            deadline_ms=168 * 3_600_000,
                            last_peak_check_ms=3_600_000,
                            last_funding_settled_ms=0,
                            pending_exit_reason="trailing_stop_20pct",
                        )
                    },
                )
                with open(os.path.join(state_dir, "state.json"), "w", encoding="utf-8") as f:
                    json.dump(st_resume.to_dict(), f)

                res_resume = env_mod.preflight_live_small_account(
                    env_path,
                    state_dir=state_dir,
                    expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                    allow_existing_positions=True,
                    hmac_key_file=key_path,
                )
                self.assertEqual(res_resume["event"], "live_small_preflight_ok")
                self.assertEqual(res_resume["pending_exits_count"], 1)

            # Unmanaged resting entry order (e.g. $4,000 Buy limit) MUST fail even with allow_existing_positions=True,
            # both when flat and when holding a tracked position; only reduceOnly=True Sell on tracked long is allowed.
            def _make_orders_mock(live_rows: list[dict], order_rows: list[dict]):
                def _fn(method: str, path: str, body_or_query: str) -> dict:
                    if path == "/v5/user/query-api":
                        return {"retCode": 0, "result": {"userID": "uid-e3a-sub"}}
                    if path == "/v5/account/wallet-balance":
                        return {"retCode": 0, "result": {"list": [{"totalEquity": "110.0"}]}}
                    if path == "/v5/position/list":
                        if "symbol=BTCUSDT" in body_or_query:
                            return {"retCode": 0, "result": {"list": [{"symbol": "BTCUSDT", "positionIdx": 0, "size": "0"}]}}
                        return {"retCode": 0, "result": {"list": live_rows, "nextPageCursor": ""}}
                    if path == "/v5/order/realtime":
                        return {"retCode": 0, "result": {"list": order_rows, "nextPageCursor": ""}}
                    raise AssertionError(f"unexpected {method} {path}")
                return _fn

            flat_with_entry_order = _make_orders_mock(
                [],
                [{"symbol": "BTCUSDT", "side": "Buy", "reduceOnly": False, "orderId": "ord-rogue-buy"}],
            )
            with mock.patch.dict(os.environ, env_vars), mock.patch.object(
                BybitV5LiveSmallBroker, "_signed_request", side_effect=flat_with_entry_order
            ):
                with self.assertRaises(RiskRejectionError) as ctx:
                    env_mod.preflight_live_small_account(
                        env_path,
                        state_dir=os.path.join(td, "empty_state"),
                        expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                        allow_existing_positions=True,
                        hmac_key_file=key_path,
                    )
                self.assertIn("non-reduce-only", str(ctx.exception))

            tracked_with_non_ro_sell = _make_orders_mock(
                [{"symbol": "RIVERUSDT", "side": "Buy", "size": "5", "positionIdx": 0, "avgPrice": "4.0", "markPrice": "4.5"}],
                [{"symbol": "RIVERUSDT", "side": "Sell", "reduceOnly": False, "orderId": "ord-non-ro"}],
            )
            with mock.patch.dict(os.environ, env_vars), mock.patch.object(
                BybitV5LiveSmallBroker, "_signed_request", side_effect=tracked_with_non_ro_sell
            ):
                with self.assertRaises(RiskRejectionError):
                    env_mod.preflight_live_small_account(
                        env_path,
                        state_dir=state_dir,
                        expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                        allow_existing_positions=True,
                        hmac_key_file=key_path,
                    )

            tracked_with_ro_exit = _make_orders_mock(
                [{"symbol": "RIVERUSDT", "side": "Buy", "size": "5", "positionIdx": 0, "avgPrice": "4.0", "markPrice": "4.5"}],
                [{"symbol": "RIVERUSDT", "side": "Sell", "reduceOnly": True, "orderId": "ord-ro-sl"}],
            )
            with mock.patch.dict(os.environ, env_vars), mock.patch.object(
                BybitV5LiveSmallBroker, "_signed_request", side_effect=tracked_with_ro_exit
            ):
                res_ro = env_mod.preflight_live_small_account(
                    env_path,
                    state_dir=state_dir,
                    expected_profile=StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100,
                    allow_existing_positions=True,
                    hmac_key_file=key_path,
                )
                self.assertEqual(res_ro["event"], "live_small_preflight_ok")
                self.assertEqual(res_ro["open_orders_count"], 1)


if __name__ == "__main__":
    unittest.main()
