"""Run with the oracle Python environment: python3 tests/shadow_compare_test.py."""
from contextlib import redirect_stdout
import io
import json
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import numpy as np

import shadow_compare as shadow


def line(**fields):
    return json.dumps(fields) + "\n"


class ShadowComparison(unittest.TestCase):
    def setUp(self):
        self.engine = SimpleNamespace(
            symbols=["BTCUSDT"], cb_cooldown_ms=3600000, cb_blocked_until_ms=0,
            scorer=SimpleNamespace(feature_names=["x"], score_batch=lambda _: np.array([0.75])),
            _append_bar=Mock(),
            _compute_features_and_breaker=Mock(return_value=(np.array([[1.0]], np.float32), False)),
        )
        self.header = line(schema="monday.strategy_b.features.v1", symbols=self.engine.symbols)
        self.minute = dict(bar_close_ms=120000, decision_ms=121500,
                           rows=[[1, 2, 1, 2, 0]], threshold=0.75)
        self.meta = dict(schema="monday.strategy_b.shadow.v1", symbols=self.engine.symbols,
                         feature_names=["x"], model_sha256=shadow.MODEL,
                         warmup_bars=1, depth_bps=200, cb_cooldown_ms=3600000,
                         initial_cb_blocked_until_ms=0)
        self.result = dict(bar_close_ms=120000, decision_ms=121500, decision_ns=100,
                           features=[[1.0]], scores=[0.75], breaker=dict(triggered=False),
                           cb_active=False, cb_blocked_until_ms=0,
                           conditioned=dict(threshold=0.75, eligible=[True]))

    def run_stream(self, reply, status=0):
        child = SimpleNamespace(stdin=io.StringIO(), stdout=io.StringIO(line(**self.meta) + reply),
                                wait=Mock(return_value=status))
        output = io.StringIO()
        with patch.object(shadow, "WARMUP", 1), redirect_stdout(output):
            code = shadow.stream(self.engine, "test", child, iter([self.header, line(**self.minute)]))
        self.assertTrue(child.stdin.closed)
        return code, json.loads(output.getvalue())

    def test_same_decision_and_inclusive_threshold(self):
        code, record = self.run_stream(line(**self.result))
        self.assertEqual((code, record["mismatches"]), (0, []))
        self.assertEqual(record["scores"], [0.75])
        self.engine._compute_features_and_breaker.assert_called_once_with(200.0, 121500)

    def test_differences_include_actual_values(self):
        self.result.update(features=[[1.1]], scores=[0.74], cb_active=True,
                           breaker=dict(triggered=True), cb_blocked_until_ms=10,
                           conditioned=dict(threshold=0.75, eligible=[False]))
        code, record = self.run_stream(line(**self.result))
        self.assertEqual(code, 1)
        diffs = {row["field"]: row for row in record["mismatches"]}
        self.assertEqual(set(diffs), {"scores", "features", "triggered", "cb_active",
                                      "cb_blocked_until_ms", "conditioned"})
        self.assertEqual(diffs["scores"], dict(field="scores", index=[0], python=0.75, rust=0.74))

    def test_cooldown_and_optional_threshold(self):
        self.engine._compute_features_and_breaker.side_effect = [
            (np.array([[1.0]]), triggered) for triggered in (True, False, False)]
        first, _ = shadow.decision(self.engine, 120000, 0.1)
        self.assertEqual(first["conditioned"]["eligible"], [False])
        second, _ = shadow.decision(self.engine, 180000, None)
        self.assertTrue(second["cb_active"])
        self.assertIsNone(second["conditioned"])
        third, _ = shadow.decision(self.engine, 3720000, 0.75)
        self.assertEqual(third["conditioned"]["eligible"], [True])

    def test_malformed_or_incomplete_input(self):
        for change in (dict(rows=[]), dict(rows=[[1, 1, 2, 1, 0]]), dict(threshold=float("nan")),
                       dict(decision_ms=180000), dict(bar_close_ms=True), dict(extra=1)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                shadow.ingest(self.engine, self.minute | change, None)
        with self.assertRaises(ValueError):
            shadow.ingest(self.engine, self.minute, 120000)
        for raw in ('{"x":1,"x":2}\n', '{}', '[]\n'):
            with self.assertRaises(ValueError):
                shadow.packet(raw)

    def test_rejects_bad_identity_shape_or_nonfinite_score(self):
        for change in (dict(decision_ms=120000), dict(scores=[]), dict(scores=[True]),
                       dict(scores=[float("nan")]), dict(features=[[None]])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.run_stream(line(**(self.result | change)))
        self.meta["model_sha256"] = "wrong"
        with self.assertRaises(ValueError):
            self.run_stream(line(**self.result))

    def test_rejects_early_exit_unterminated_line_extra_output_or_bad_status(self):
        complete = line(**self.result)
        for reply, status in (("", 0), (complete.rstrip(), 0), (complete * 2, 0), (complete, 1)):
            with self.subTest(status=status), self.assertRaises(ValueError):
                self.run_stream(reply, status)


if __name__ == "__main__":
    unittest.main()
