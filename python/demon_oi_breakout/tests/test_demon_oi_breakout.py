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


if __name__ == "__main__":
    unittest.main()
