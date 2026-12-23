"""Unit tests for NBA Shadow settlement, RFC-8785 JCS verification, and historical PIT backtest."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from python.nba_backtest.historical import (
    TRADE_ONLY_FIDELITY,
    _extract_poly_moneyline_market,
    run_historical_trade_only_backtest,
)
from python.nba_backtest.settlement import (
    GameOutcome,
    compute_forecast_metrics,
    parse_polymarket_gamma_resolution,
    resolve_live_outcomes_for_games,
    settle_shadow_state_dir,
    settle_single_position,
    verify_and_load_snapshots,
)
from python.nba_backtest.spec import (
    NbaBacktestSpec,
    build_kalshi_nba_event_ticker,
    canonical_jcs_string,
    compute_fair_prob_l2,
    devig_two_way_moneylines,
    normalize_espn_team_abbr,
    polymarket_v2_taker_fee_per_share,
    sha256_jcs_value,
)


def _make_signed_frame(body: dict) -> dict:
    out = dict(body)
    out["frame_sha256"] = sha256_jcs_value(body)
    return out


class TestSpecAndJcs(unittest.TestCase):
    def test_jcs_number_and_key_ordering_match_rfc8785(self) -> None:
        sample = {"b": -0.0, "a": 1e-7, "c": 0.000001, "d": 100.0}
        self.assertEqual(
            canonical_jcs_string(sample),
            '{"a":1e-7,"b":0,"c":0.000001,"d":100}',
        )

    def test_team_normalization_kalshi_ticker_and_v2_fee(self) -> None:
        self.assertEqual(normalize_espn_team_abbr("wsh"), "WAS")
        self.assertEqual(normalize_espn_team_abbr("gs"), "GSW")
        self.assertEqual(
            build_kalshi_nba_event_ticker("2026-12-20", "was", "bkn"),
            "KXNBAGAME-26DEC20WASBKN",
        )
        self.assertAlmostEqual(polymarket_v2_taker_fee_per_share(0.50), 0.0125, places=9)
        self.assertAlmostEqual(polymarket_v2_taker_fee_per_share(0.90), 0.0045, places=9)
        self.assertEqual(polymarket_v2_taker_fee_per_share(0.0), 0.0)
        devig = devig_two_way_moneylines(140.0, -165.0)
        assert devig is not None
        self.assertAlmostEqual(devig[0] + devig[1], 1.0, places=9)

    def test_injury_gate_mutes_stale_positive_bpi(self) -> None:
        spec = NbaBacktestSpec()
        fair = compute_fair_prob_l2(
            0.485,
            kalshi_mid=0.485,
            sportsbook_prob=0.491,
            bpi_prob=0.663,
            team_out_count=5,
            opp_out_count=2,
            spec=spec,
        )
        self.assertLess(fair, 0.49)


class TestShadowSettlement(unittest.TestCase):
    def test_settle_single_position_maker_and_taker_math(self) -> None:
        outcome = GameOutcome(
            poly_slug="nba-lal-bos-2026-12-20",
            date_iso="2026-12-20",
            away_team="LAL",
            home_team="BOS",
            winner_team="LAL",
            away_score=112,
            home_score=108,
            espn_verified=True,
            poly_verified=True,
        )
        # Zero-fee Maker win: $100 at 0.50 -> 200 shares -> payout $200 -> net +$100
        maker_win = settle_single_position(
            {
                "quote_key": "nba-lal-bos-2026-12-20:LAL",
                "poly_slug": "nba-lal-bos-2026-12-20",
                "team": "LAL",
                "fill_mode": "maker_zero_fee_bid",
                "entry_price": 0.50,
                "fee_per_share": 0.0,
                "notional_usd": 100.0,
                "filled_utc_ms": 1_797_800_000_000,
            },
            outcome,
        )
        self.assertTrue(maker_win["won"])
        self.assertAlmostEqual(maker_win["realized_pnl_usd"], 100.0, places=4)

        # Taker loss with V2 fee: $100 at 0.50 (200 shares), fee 0.0125/share = $2.50 -> net -$102.50
        taker_loss = settle_single_position(
            {
                "quote_key": "nba-lal-bos-2026-12-20:BOS",
                "poly_slug": "nba-lal-bos-2026-12-20",
                "team": "BOS",
                "fill_mode": "taker_shock_snipe",
                "entry_price": 0.50,
                "fee_per_share": 0.0125,
                "notional_usd": 100.0,
                "filled_utc_ms": 1_797_800_000_000,
            },
            outcome,
        )
        self.assertFalse(taker_loss["won"])
        self.assertAlmostEqual(taker_loss["realized_pnl_usd"], -102.5, places=4)

    def test_verify_and_settle_shadow_state_dir_and_reject_tamper(self) -> None:
        spec = NbaBacktestSpec()
        with tempfile.TemporaryDirectory() as tmp:
            state_dir = Path(tmp)
            frame1 = _make_signed_frame(
                {
                    "captured_utc_ms": 1_797_800_000_000,
                    "date_iso": "2026-12-20",
                    "prev_frame_sha256": "0" * 64,
                    "spec_sha256": spec.sha256(),
                    "spec_version": spec.spec_version,
                    "games": [
                        {
                            "date_iso": "2026-12-20",
                            "away_team": "LAL",
                            "home_team": "BOS",
                            "poly_slug": "nba-lal-bos-2026-12-20",
                            "clock_window": "pre_game_safe",
                            "away_report": {
                                "team": "LAL",
                                "poly_mid": 0.50,
                                "kalshi_mid": 0.58,
                                "sportsbook_prob": 0.60,
                                "fair_prob_l2": 0.55,
                            },
                            "home_report": {
                                "team": "BOS",
                                "poly_mid": 0.50,
                                "kalshi_mid": 0.42,
                                "sportsbook_prob": 0.40,
                                "fair_prob_l2": 0.45,
                            },
                        }
                    ],
                }
            )
            snap_path = state_dir / "snapshots.jsonl"
            snap_path.write_text(canonical_jcs_string(frame1) + "\n", encoding="utf-8")

            ledger = {
                "last_applied_frame_sha256": frame1["frame_sha256"],
                "open_maker_quotes": {},
                "filled_positions": [
                    {
                        "quote_key": "nba-lal-bos-2026-12-20:LAL",
                        "poly_slug": "nba-lal-bos-2026-12-20",
                        "team": "LAL",
                        "token_id": "tok-lal",
                        "fill_mode": "maker_zero_fee_bid",
                        "entry_price": 0.50,
                        "fee_per_share": 0.0,
                        "notional_usd": 50.0,
                        "fair_prob_l2": 0.55,
                        "filled_utc_ms": 1_797_800_000_000,
                        "realized_pnl_usd": None,
                    }
                ],
                "canceled_quotes": [{"quote_key": "x", "reason": "clock_transition:tipoff_freeze", "canceled_utc_ms": 1_797_805_000_000}],
            }
            (state_dir / "shadow_ledger.json").write_text(json.dumps(ledger), encoding="utf-8")

            outcomes = {
                "nba-lal-bos-2026-12-20": GameOutcome(
                    poly_slug="nba-lal-bos-2026-12-20",
                    date_iso="2026-12-20",
                    away_team="LAL",
                    home_team="BOS",
                    winner_team="LAL",
                    settled_utc_ms=1_797_812_000_000,
                    espn_verified=True,
                    poly_verified=True,
                )
            }
            report = settle_shadow_state_dir(state_dir, outcomes=outcomes, spec=spec)
            self.assertEqual(report["settled_trade_count"], 1)
            self.assertEqual(report["wins"], 1)
            self.assertAlmostEqual(report["total_realized_pnl_usd"], 50.0, places=4)
            self.assertEqual(report["max_drawdown_pct"], 0.0)
            self.assertEqual(report["equity_curve_order"], "settled_utc_ms")
            self.assertGreater(report["forecast_metrics"]["brier_skill_vs_poly"], 0.0)

            # Mismatched ledger `last_applied_frame_sha256` vs verified snapshot chain must fail closed!
            bad_ledger = dict(ledger)
            bad_ledger["last_applied_frame_sha256"] = "f" * 64
            (state_dir / "shadow_ledger.json").write_text(json.dumps(bad_ledger), encoding="utf-8")
            with self.assertRaises(ValueError):
                settle_shadow_state_dir(state_dir, outcomes=outcomes, spec=spec)
            (state_dir / "shadow_ledger.json").write_text(json.dumps(ledger), encoding="utf-8")

            # Complementary positions in the same game aggregate into ONE settlement event (0% drawdown, not fake 1.96%!)
            hedged_ledger = dict(ledger)
            hedged_ledger["filled_positions"] = [
                {
                    "quote_key": "nba-lal-bos-2026-12-20:LAL",
                    "poly_slug": "nba-lal-bos-2026-12-20",
                    "team": "LAL",
                    "token_id": "tok-lal",
                    "fill_mode": "maker_zero_fee_bid",
                    "entry_price": 0.50,
                    "fee_per_share": 0.0,
                    "notional_usd": 100.0,
                    "fair_prob_l2": 0.55,
                    "filled_utc_ms": 1_797_800_000_000,
                    "realized_pnl_usd": None,
                },
                {
                    "quote_key": "nba-lal-bos-2026-12-20:BOS",
                    "poly_slug": "nba-lal-bos-2026-12-20",
                    "team": "BOS",
                    "token_id": "tok-bos",
                    "fill_mode": "maker_zero_fee_bid",
                    "entry_price": 0.50,
                    "fee_per_share": 0.0,
                    "notional_usd": 100.0,
                    "fair_prob_l2": 0.45,
                    "filled_utc_ms": 1_797_801_000_000,
                    "realized_pnl_usd": None,
                },
            ]
            (state_dir / "shadow_ledger.json").write_text(json.dumps(hedged_ledger), encoding="utf-8")
            hedged_report = settle_shadow_state_dir(state_dir, outcomes=outcomes, spec=spec)
            self.assertEqual(hedged_report["settled_game_count"], 1)
            self.assertAlmostEqual(hedged_report["total_realized_pnl_usd"], 0.0, places=4)
            self.assertEqual(hedged_report["max_drawdown_pct"], 0.0)

            # Missing settled_utc_ms fails closed on drawdown (None instead of fill-order artifact)
            no_ts_outcomes = {
                "nba-lal-bos-2026-12-20": GameOutcome(
                    poly_slug="nba-lal-bos-2026-12-20",
                    date_iso="2026-12-20",
                    away_team="LAL",
                    home_team="BOS",
                    winner_team="LAL",
                    settled_utc_ms=None,
                    espn_verified=True,
                    poly_verified=True,
                )
            }
            no_ts_report = settle_shadow_state_dir(state_dir, outcomes=no_ts_outcomes, spec=spec)
            self.assertIsNone(no_ts_report["max_drawdown_pct"])
            self.assertEqual(no_ts_report["equity_curve_order"], "unavailable_missing_settled_utc_ms")

            # Pending offline outcomes must NOT settle positions or score forecast metrics!
            pending_outcomes = {
                "nba-lal-bos-2026-12-20": GameOutcome(
                    poly_slug="nba-lal-bos-2026-12-20",
                    date_iso="2026-12-20",
                    away_team="LAL",
                    home_team="BOS",
                    winner_team="LAL",
                    settled_utc_ms=1_797_812_000_000,
                    espn_verified=True,
                    poly_verified=True,
                    status="pending",
                )
            }
            pending_report = settle_shadow_state_dir(
                state_dir, outcomes=pending_outcomes, spec=spec
            )
            self.assertEqual(pending_report["settled_trade_count"], 0)
            self.assertEqual(pending_report["unsettled_trade_count"], 2)
            self.assertEqual(
                pending_report["forecast_metrics"]["settled_pregame_games"], 0
            )

            # Tamper with snapshots.jsonl -> fail closed immediately!
            tampered = dict(frame1)
            tampered["date_iso"] = "2026-12-21"
            snap_path.write_text(canonical_jcs_string(tampered) + "\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_and_load_snapshots(snap_path)

    def test_venue_disagreement_fails_closed(self) -> None:
        def fake_fetch(url: str) -> object:
            if "espn.com" in url:
                return {
                    "events": [
                        {
                            "competitions": [
                                {
                                    "status": {"type": {"completed": True, "state": "post"}},
                                    "competitors": [
                                        {"homeAway": "away", "team": {"abbreviation": "WSH"}, "score": "102"},
                                        {"homeAway": "home", "team": {"abbreviation": "BKN"}, "score": "105"},
                                    ],
                                }
                            ]
                        }
                    ]
                }
            # Gamma claims Wizards won -> venue disagreement must fail closed!
            return [
                {
                    "markets": [
                        {
                            "closed": True,
                            "outcomes": ["Wizards", "Nets"],
                            "outcomePrices": ["1", "0"],
                        }
                    ]
                }
            ]

        resolved, issues = resolve_live_outcomes_for_games(
            [
                {
                    "poly_slug": "nba-was-bkn-2026-12-20",
                    "date_iso": "2026-12-20",
                    "away_team": "WAS",
                    "home_team": "BKN",
                }
            ],
            fetch_fn=fake_fetch,
        )
        self.assertEqual(resolved, {})
        self.assertTrue(any("venue_winner_disagreement" in i["reason"] for i in issues))

    def test_brier_skill_uses_strictly_paired_games_only(self) -> None:
        latest = {
            "g1": {
                "away_team": "LAL",
                "away_report": {"poly_mid": 0.8, "fair_prob_l2": 0.6},
            },
            "g2": {
                "away_team": "OKC",
                "away_report": {"poly_mid": 0.1, "fair_prob_l2": None},
            },
        }
        outcomes = {
            "g1": GameOutcome("g1", "2026-12-20", "LAL", "BOS", "LAL", status="final"),
            "g2": GameOutcome("g2", "2026-12-20", "OKC", "DEN", "OKC", status="final"),
        }
        metrics = compute_forecast_metrics(latest, outcomes)
        self.assertEqual(metrics["paired_l2_vs_poly_n"], 1)
        # Only g1 is paired: poly Brier=(0.8-1)^2=0.04, l2 Brier=(0.6-1)^2=0.16 -> skill=-3.0
        self.assertAlmostEqual(metrics["brier_skill_vs_poly"], -3.0, places=6)

    def test_gamma_moneyline_filter_and_closed_time_never_fallback_to_end_date(self) -> None:
        ev = {
            "markets": [
                {
                    "closed": True,
                    "sportsMarketType": "spreads",
                    "question": "Spread: Lakers (-4.5)",
                    "outcomes": ["Lakers", "Celtics"],
                    "outcomePrices": ["0", "1"],
                    "clobTokenIds": '["tok-spread-lal", "tok-spread-bos"]',
                    "conditionId": "0xspread",
                    "closedTime": "2026-12-21T03:00:00Z",
                },
                {
                    "closed": True,
                    "sportsMarketType": "moneyline",
                    "question": "Lakers vs. Celtics",
                    "outcomes": ["Lakers", "Celtics"],
                    "outcomePrices": ["1", "0"],
                    "clobTokenIds": '["tok-ml-lal", "tok-ml-bos"]',
                    "conditionId": "0xml",
                    "endDate": "2026-12-21T05:00:00Z",
                },
            ]
        }
        mkt = _extract_poly_moneyline_market(ev, "LAL", "BOS")
        assert mkt is not None
        self.assertEqual(mkt["away_token_id"], "tok-ml-lal")
        winner, closed_ms = parse_polymarket_gamma_resolution(ev)
        self.assertEqual(winner, "LAL")
        # Must NOT fall back to `endDate` when `closedTime` is absent!
        self.assertIsNone(closed_ms)

    def test_unclosed_polymarket_stays_unsettled_even_when_espn_is_final(self) -> None:
        def fake_fetch(url: str) -> object:
            if "espn.com" in url:
                return {
                    "events": [
                        {
                            "competitions": [
                                {
                                    "status": {"type": {"completed": True, "state": "post"}},
                                    "competitors": [
                                        {"homeAway": "away", "team": {"abbreviation": "WSH"}, "score": "102"},
                                        {"homeAway": "home", "team": {"abbreviation": "BKN"}, "score": "105"},
                                    ],
                                }
                            ]
                        }
                    ]
                }
            # Gamma market is not yet closed -> must NOT settle fail-open!
            return [{"markets": [{"closed": False, "outcomes": ["Wizards", "Nets"], "outcomePrices": ["0.01", "0.99"]}]}]

        resolved, issues = resolve_live_outcomes_for_games(
            [
                {
                    "poly_slug": "nba-was-bkn-2026-12-20",
                    "date_iso": "2026-12-20",
                    "away_team": "WAS",
                    "home_team": "BKN",
                }
            ],
            fetch_fn=fake_fetch,
        )
        self.assertEqual(resolved, {})
        self.assertTrue(any(i["reason"] == "polymarket_final_unverified" for i in issues))


class TestHistoricalTradeOnlyBacktest(unittest.TestCase):
    def test_pit_violation_raises_and_valid_dataset_evaluates_with_control_arm(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ds_path = Path(tmp) / "history.jsonl"
            records = [
                {
                    "date_iso": "2026-12-18",
                    "poly_slug": "nba-lal-bos-2026-12-18",
                    "away_team": "LAL",
                    "home_team": "BOS",
                    "tipoff_utc_s": 1_797_640_000,
                    "settled_utc_ms": 1_797_650_000_000,
                    "poly_trade_ts": 1_797_639_700,
                    "kalshi_candle_end_ts": 1_797_639_600,
                    "winner_team": "LAL",
                    "poly_final_volume_usd_non_pit": 50_000.0,
                    "poly_pre_tipoff_point_count": 60,
                    "poly_away_last_trade": 0.45,
                    "kalshi_away_mid": 0.58,
                    "espn_closing_away_prob_non_pit": 0.57,
                },
                {
                    "date_iso": "2026-12-19",
                    "poly_slug": "nba-okc-den-2026-12-19",
                    "away_team": "OKC",
                    "home_team": "DEN",
                    "tipoff_utc_s": 1_797_726_400,
                    "poly_trade_ts": 1_797_726_100,
                    "kalshi_candle_end_ts": 1_797_726_000,
                    "winner_team": "DEN",
                    "poly_final_volume_usd_non_pit": 60_000.0,
                    "poly_pre_tipoff_point_count": 60,
                    "poly_away_last_trade": 0.52,
                    "kalshi_away_mid": 0.48,
                    "espn_closing_away_prob_non_pit": 0.47,
                },
            ]
            ds_path.write_text(
                "\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8"
            )
            report = run_historical_trade_only_backtest(
                ds_path, slippage_bps_list=(50, 100)
            )
            self.assertEqual(report["data_fidelity"], TRADE_ONLY_FIDELITY)
            self.assertFalse(report["maker_backtest_supported"])
            self.assertEqual(report["total_games"], 2)
            self.assertEqual(len(report["taker_stress_pit_kalshi_only"]), 4)
            # First game triggers L2 taker snipe at 50 bps slippage and wins!
            l2_50 = report["taker_stress_pit_kalshi_only"][0]
            self.assertEqual(l2_50["arm"], "l2_shrinkage_taker")
            self.assertEqual(l2_50["trades"], 1)
            self.assertGreater(l2_50["total_pnl_usd"], 0.0)
            self.assertEqual(l2_50["max_drawdown_pct"], 0.0)
            self.assertEqual(l2_50["drawdown_basis"], "settled_utc_ms")

            # Missing settled_utc_ms on traded game must fail closed -> max_drawdown_pct=None
            records_no_settle = [dict(r) for r in records]
            records_no_settle[0].pop("settled_utc_ms", None)
            ds_path.write_text(
                "\n".join(json.dumps(r) for r in records_no_settle) + "\n",
                encoding="utf-8",
            )
            report_no_settle = run_historical_trade_only_backtest(
                ds_path, slippage_bps_list=(50,)
            )
            self.assertIsNone(
                report_no_settle["taker_stress_pit_kalshi_only"][0]["max_drawdown_pct"]
            )
            self.assertEqual(
                report_no_settle["taker_stress_pit_kalshi_only"][0]["drawdown_basis"],
                "unavailable_missing_settled_utc_ms",
            )

            # Missing kalshi_candle_end_ts with a valid kalshi_away_mid must fail closed!
            records_missing_kts = [dict(r) for r in records]
            records_missing_kts[0]["kalshi_candle_end_ts"] = None
            ds_path.write_text(
                "\n".join(json.dumps(r) for r in records_missing_kts) + "\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                run_historical_trade_only_backtest(ds_path)

            # Inject a trade 10s before tipoff (violating 180s freeze cutoff) -> must fail closed!
            records[0]["poly_trade_ts"] = records[0]["tipoff_utc_s"] - 10
            ds_path.write_text(
                "\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8"
            )
            with self.assertRaises(ValueError):
                run_historical_trade_only_backtest(ds_path)


if __name__ == "__main__":
    unittest.main()
