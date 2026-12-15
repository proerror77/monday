"""Set PAPER_SHADOW to the trusted example binary for the restart integration tests."""
import gzip
import hashlib
import json
import os
from pathlib import Path
import tempfile
import unittest

import shadow_recovery as drill


def row(t, values, delay=0):
    close = t * drill.MINUTE
    return drill.canonical(dict(bar_close_ms=close, decision_ms=close + delay,
                                threshold=0.0, rows=values)) + b"\n"


def header(symbols):
    return drill.canonical(dict(schema="monday.strategy_b.features.v1", symbols=symbols)) + b"\n"


class Integrity(unittest.TestCase):
    def test_digest_rejects_drift_and_torn_artifacts(self):
        with tempfile.TemporaryDirectory() as directory:
            artifact = Path(directory) / "observed"
            expected = hashlib.sha256(b"v1").hexdigest()
            for bad in (b"v2", b"v", b"v1\n"):
                artifact.write_bytes(bad)
                with self.assertRaisesRegex(ValueError, "artifact mismatch"):
                    drill.pinned(artifact, expected)

    def test_duplicate_gap_short_and_torn_streams(self):
        stream = [header([]), *(row(t, []) for t in range(1, 1512))]
        for broken in (stream[:100] + stream[99:], stream[:100] + stream[101:], stream[:-4]):
            with self.assertRaises(ValueError):
                drill.journal(b"".join(broken))
        with self.assertRaisesRegex(ValueError, "torn journal"):
            drill.journal(b"".join(stream)[:-1])


@unittest.skipUnless(os.getenv("PAPER_SHADOW"), "set PAPER_SHADOW for the Rust drill")
class Restart(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.binary = Path(os.environ["PAPER_SHADOW"]).resolve(strict=True)
        fixture = Path(__file__).parent / "fixtures/strategy_b_v2_layer1_golden_fixtures.json.gz"
        with gzip.open(fixture) as f:
            cases = json.load(f)["scenarios"]
        cls.crash = next(c for c in cases if c["name"] == "btc_crash_cb_trigger")

    def test_golden_crash_triggers_under_full_and_bounded_replay(self):
        case = self.crash
        stream = [header(case["symbols"])]
        for t in range(1, 1512):
            i = max(0, t - 1509 + drill.WARM - 1)
            i = min(i, drill.WARM - 1)
            values = [[case[key][s][i] for key in ("O", "H", "L", "C", "TV")]
                      for s in range(36)]
            stream.append(row(t, values))
        (_, decisions), _ = drill.replay(self.binary, stream)
        self.assertTrue(json.loads(decisions[-3])["breaker"]["triggered"])
        self.assertEqual(drill.drill(self.binary, stream, 1)["compared_decisions"], 3)

    def test_delayed_trigger_still_blocks_at_sixty_minutes(self):
        # Eight simultaneous wicks trigger for 15 decisions. Only the final
        # trigger falls inside the retained window. Its delayed clock matters.
        stream = [header(self.crash["symbols"])]
        for t in range(1, 1512):
            values = [[1, 1.02 if t == 1435 and s < 8 else 1, 1, 1, 1] for s in range(36)]
            stream.append(row(t, values, 59999 if t == 1449 else 0))
        (_, decisions), _ = drill.replay(self.binary, stream)
        final = list(map(json.loads, decisions[-3:]))
        self.assertTrue(final[0]["cb_active"])
        self.assertEqual(final[0]["cb_blocked_until_ms"], 1509 * drill.MINUTE + 59999)
        self.assertFalse(any(final[0]["conditioned"]["eligible"]))
        self.assertFalse(final[1]["cb_active"])
        self.assertEqual(drill.drill(self.binary, stream, 1)["compared_decisions"], 3)
        # One bar too few loses the last trigger and opens eligibility early.
        shortened = [stream[0], *stream[-(drill.KEEP + drill.FOLLOW - 1):]]
        (_, unsafe), _ = drill.replay(self.binary, shortened)
        self.assertFalse(json.loads(unsafe[-3])["cb_active"])

    def test_expired_deadline_requires_the_older_trigger(self):
        stream = [header(self.crash["symbols"])]
        for t in range(1, 1512):
            values = [[1, 1.02 if t == 1434 and s < 8 else 1, 1, 1, 1] for s in range(36)]
            stream.append(row(t, values))
        result = drill.drill(self.binary, stream, 1)
        self.assertEqual(result["bounded_bars"], drill.KEEP + 1 + drill.FOLLOW)
        shortened = [stream[0], *stream[-(drill.KEEP + drill.FOLLOW):]]
        (_, unsafe), _ = drill.replay(self.binary, shortened)
        self.assertEqual(json.loads(unsafe[-3])["cb_blocked_until_ms"], 0)
        self.assertNotEqual(result["checkpoint_deadline_ms"], 0)


if __name__ == "__main__":
    unittest.main()
