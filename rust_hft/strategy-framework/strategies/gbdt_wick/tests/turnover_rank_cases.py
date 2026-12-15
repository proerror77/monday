"""Emit finite turnover tie probes for paper_compare.py --cases on stdout."""

import gzip
import hashlib
import json
from pathlib import Path
import sys


LAYER1_SHA256 = "fc11a749884613b37462f3c756e85f5c5b75eb2947e872e9d1e9cff4393ab59f"


def main():
    fixture = Path(__file__).parent / "fixtures/strategy_b_v2_layer1_golden_fixtures.json.gz"
    raw = gzip.decompress(fixture.read_bytes())
    if hashlib.sha256(raw).hexdigest() != LAYER1_SHA256:
        raise ValueError("unexpected layer-1 fixture")
    data = json.loads(raw)
    edge = next(s for s in data["scenarios"] if s["name"] == "zero_turnover_flat_bar_edge")
    base = {k: edge[k] for k in ("symbols", "ts_ms", "depth_bps", "O", "H", "L", "C")}
    # Keep expected outputs out of the replay input. Each implementation computes its own.
    cases = [
        dict(base, name=edge["name"], TV=edge["TV"]),
        dict(base, name="all_equal", TV=[[42.0] * 1445 for _ in range(36)]),
        dict(base, name="six_groups",
             TV=[[36 - s] * 5 + [s % 6] * 1440 for s in range(36)]),
    ]
    packet = dict(model_sha256=data["model_sha256"], feature_names=data["feature_names"],
                  scenarios=cases)
    encoded = json.dumps(packet, allow_nan=False, separators=(",", ":")).encode()
    sys.stdout.buffer.write(gzip.compress(encoded, mtime=0))


if __name__ == "__main__":
    main()
