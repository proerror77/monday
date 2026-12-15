"""Run python3 tests/shadow_acceptance_test.py. All records here are synthetic."""
import copy
import hashlib
import io
import json
import unittest

import shadow_acceptance as audit


def encode(obj):
    return (json.dumps(obj, separators=(",", ":")) + "\n").encode()


class Acceptance(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.symbols = audit.frozen_symbols()
        cls.first = 1_800_000_000_000  # 2027-01-15 08:00 UTC
        cls.row = [1, 2, 1, 2, 0]
        cls.inputs = [encode(dict(schema="monday.strategy_b.features.v1", symbols=cls.symbols))]
        prefix = hashlib.sha256(cls.inputs[0])
        cls.results = []
        cls.bars = []
        cls.signals = []
        # Six eligible, with tied rounded scores. Only five appear on the wire.
        scores = [0.70001 + i * 0.000001 for i in range(6)] + [0.1] * 30
        entries = [dict(sym=s, sleeve="bps_200__long_only", score=0.7, thr=0.6)
                   for s in cls.symbols[:5]]
        for i in range(1 - audit.WARMUP - audit.COOLDOWN, 2):
            t = cls.first + i * audit.MINUTE
            line = encode(dict(bar_close_ms=t, decision_ms=t + 1500, threshold=0.6,
                               rows=[cls.row] * len(cls.symbols)))
            cls.inputs.append(line)
            prefix.update(line)
            if i >= -audit.COOLDOWN:
                cls.results.append(dict(source=audit.TOKYO, model=audit.MODEL, mismatches=[],
                                        bar_close_ms=t, decision_ms=t + 1500,
                                        input_sha256=prefix.hexdigest(), scores=scores,
                                        cb_active=False, triggered=False, cb_blocked_until_ms=0,
                                        conditioned=dict(threshold=0.6,
                                                         eligible=[s >= 0.6 for s in scores])))
            if i >= 0:
                cls.bars.extend([[t, s, cls.row, t + 300, t + 200] for s in cls.symbols])
                cls.signals.append(dict(ts_utc=f"2027-01-15T08:0{i}:01Z", n_armed=6,
                                        cb_active=False, open_positions=0, top5=entries))

    def run_check(self, *, inputs=None, results=None, bars=None, signals=None):
        def stream(values):
            return io.BytesIO(b"".join(map(encode, values)))
        return audit.check(io.BytesIO(b"".join(self.inputs if inputs is None else inputs)),
                           stream(self.results if results is None else results),
                           stream(self.bars if bars is None else bars),
                           stream(self.signals if signals is None else signals), self.first, 2)

    def test_complete_flat_window(self):
        report = self.run_check()
        self.assertEqual(report["matched_minutes"], 2)
        self.assertEqual(report["armed"], 12)
        self.assertEqual(report["threshold_visible_minutes"], 2)
        self.assertEqual(report["confirmed_bars"], 72)

    def test_missing_duplicate_or_surplus_evidence(self):
        for key in ("signals", "bars", "results", "inputs"):
            values = getattr(self, key)
            for invalid in (values[:-1], values + [values[-1]]):
                with self.subTest(key=key), self.assertRaises(ValueError):
                    self.run_check(**{key: invalid})

    def test_input_identity_and_continuity(self):
        bad_header = encode(dict(schema="monday.strategy_b.features.v1", symbols=self.symbols[::-1]))
        for inputs in ([bad_header] + self.inputs[1:], self.inputs[:5] + self.inputs[6:],
                       [self.inputs[0], self.inputs[1].replace(b"[1,2,1,2,0]", b"[1,2,1,2,9]")] +
                       self.inputs[2:]):
            with self.assertRaises(ValueError):
                self.run_check(inputs=inputs)

    def test_late_or_mismatched_confirmations(self):
        for index, bad in ((1, "OTHER"), (2, [1, 2, 1, 2, 9]),
                           (3, self.first + 1501), (4, self.first - 1)):
            bars = copy.deepcopy(self.bars)
            bars[0][index] = bad
            with self.subTest(index=index), self.assertRaises(ValueError):
                self.run_check(bars=bars)

    def test_rejects_forged_comparison(self):
        for field, value in (("model", "wrong"), ("source", "other"), ("mismatches", [1]),
                             ("triggered", True), ("input_sha256", "stale"),
                             ("scores", [0.1] * 36), ("decision_ms", self.first + 101)):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.run_check(results=self.results[:-1] + [{**self.results[-1], field: value}])

    def test_requires_exact_observed_projection(self):
        top = self.signals[0]["top5"]
        for key, value in (("top5", top[::-1]), ("top5", [{**top[0], "thr": 0.7}] + top[1:]),
                           ("open_positions", 1), ("n_armed", 5), ("cb_active", True)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.run_check(signals=[{**self.signals[0], key: value}, self.signals[1]])


if __name__ == "__main__":
    unittest.main()
