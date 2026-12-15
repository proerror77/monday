"""Compare one persistent Rust shadow with a pinned, isolated Python oracle.

OMP_NUM_THREADS=1 python3 shadow_compare.py --source RUNNER.py --binary paper_shadow
Feed the paper_shadow JSONL stream on stdin. Each decision yields one JSON line.
No fills or positions. Eligibility uses only the supplied threshold and cooldown.
Require a zero exit status before accepting the complete stream.
"""
import argparse
import gzip
import hashlib
import json
import math
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import types

import numpy as np

from paper_compare import MODEL, ROOT, SOURCES

MINUTE = 60_000
WARMUP = 1445
DEPTH = 200.0


def oracle(source, state):
    raw = source.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    if digest not in SOURCES:
        raise ValueError("unreviewed Python source")
    module = types.ModuleType("paper_oracle")
    exec(compile(raw, str(source), "exec"), module.__dict__)
    frozen = ROOT.parents[2] / "shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz"
    path = state / "model.json"
    path.write_bytes(gzip.decompress(frozen.read_bytes()))
    scorer = module.FrozenStrategyBV2Scorer(path, MODEL)
    engine = module.PaperPortfolioEngineV2(scorer, state)
    # Allow the Unix epoch open of the first valid minute.
    engine.last_bar_ms.fill(-1)
    return engine, digest


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON field")
    return obj


def packet(line):
    if not line.endswith("\n"):
        raise ValueError("missing or truncated JSON line")
    obj = json.loads(line, object_pairs_hook=unique)
    if not isinstance(obj, dict):
        raise ValueError("expected JSON object")
    return obj


def numeric(value):
    return type(value) in (float, int) and math.isfinite(value)


def ingest(engine, data, previous):
    close = data["bar_close_ms"]
    now = data.get("decision_ms", close)
    threshold = data.get("threshold")
    if (type(close) is not int or close < MINUTE or close % MINUTE
            or previous is not None and close != previous + MINUTE
            or type(now) is not int or not close <= now < close + MINUTE
            or threshold is not None and not (numeric(threshold) and 0 <= threshold <= 1)
            or data.keys() - {"bar_close_ms", "decision_ms", "threshold", "rows"}):
        raise ValueError("invalid or nonconsecutive minute")
    rows = data["rows"]
    if not isinstance(rows, list) or len(rows) != len(engine.symbols):
        raise ValueError("incomplete minute")
    for i, row in enumerate(rows):
        if not isinstance(row, list) or len(row) != 5 or not all(map(numeric, row)):
            raise ValueError("invalid bar")
        op, high, low, last, tv = row
        if not 0 < low <= min(op, last) <= max(op, last) <= high or tv < 0:
            raise ValueError("invalid OHLC or turnover")
        engine._append_bar(i, close - MINUTE, *row)
    return close, now, threshold


def decision(engine, now, threshold):
    start = time.perf_counter_ns()
    features, triggered = engine._compute_features_and_breaker(DEPTH, now)
    scores = engine.scorer.score_batch(features)
    elapsed = time.perf_counter_ns() - start
    if triggered:
        engine.cb_blocked_until_ms = max(engine.cb_blocked_until_ms, now + engine.cb_cooldown_ms)
    active = now < engine.cb_blocked_until_ms
    conditioned = None
    if threshold is not None:
        eligible = [not active and bool(s >= threshold) for s in scores]
        conditioned = dict(threshold=threshold, eligible=eligible)
    return dict(features=features, scores=scores, triggered=bool(triggered), cb_active=active,
                cb_blocked_until_ms=engine.cb_blocked_until_ms, conditioned=conditioned), elapsed


def compare(expected, rust):
    differences = []
    for key, tol in (("features", 1e-5), ("scores", 1e-12)):
        a = expected[key]
        values = np.asarray(rust[key], dtype=object)
        if values.shape != a.shape or not all(map(numeric, values.flat)):
            raise ValueError(f"invalid {key}")
        b = values.astype(a.dtype)
        if not np.isfinite(a).all() or not np.isfinite(b).all():
            raise ValueError(f"non-finite {key}")
        for index in np.argwhere(np.abs(a - b) > tol):
            i = tuple(index)
            differences.append(dict(field=key, index=index.tolist(), python=float(a[i]),
                                    rust=float(b[i])))
    for key in ("triggered", "cb_active", "cb_blocked_until_ms", "conditioned"):
        value = rust["breaker"]["triggered"] if key == "triggered" else rust[key]
        ref = expected[key]
        if key == "conditioned" and ref is not None and isinstance(value, dict):
            threshold = value.get("threshold")
            if numeric(threshold) and abs(threshold - ref["threshold"]) <= 1e-12:
                value = {**value, "threshold": ref["threshold"]}
        if json.dumps(ref, sort_keys=True) != json.dumps(value, sort_keys=True):
            differences.append(dict(field=key, python=ref, rust=value))
    return differences


def exchange(child, line, reply):
    # Bound the child I/O only. Input may legitimately pause between minutes.
    signal.alarm(60)
    try:
        child.stdin.write(line)
        child.stdin.flush()
        if reply:
            return packet(child.stdout.readline())
    finally:
        signal.alarm(0)


def stream(engine, digest, child, lines):
    header = next(lines, "")
    if packet(header) != {"schema": "monday.strategy_b.features.v1", "symbols": engine.symbols}:
        raise ValueError("unexpected feature schema or symbol order")
    meta = exchange(child, header, True)
    required = dict(schema="monday.strategy_b.shadow.v1", symbols=engine.symbols,
                    feature_names=engine.scorer.feature_names, model_sha256=MODEL,
                    warmup_bars=WARMUP, depth_bps=DEPTH, cb_cooldown_ms=engine.cb_cooldown_ms,
                    initial_cb_blocked_until_ms=0)
    if any(meta.get(k) != v for k, v in required.items()):
        raise ValueError("unexpected Rust shadow metadata")
    previous = None
    failed = False
    count = 0
    inputs = hashlib.sha256(header.encode())
    for count, line in enumerate(lines, 1):
        close, now, threshold = ingest(engine, packet(line), previous)
        previous = close
        inputs.update(line.encode())
        result = exchange(child, line, count >= WARMUP)
        if count < WARMUP:
            continue
        if (type(result["bar_close_ms"]) is not int or type(result["decision_ms"]) is not int
                or result["bar_close_ms"] != close or result["decision_ms"] != now
                or type(result["decision_ns"]) is not int or result["decision_ns"] < 0):
            raise ValueError("Rust decision identity or timing mismatch")
        expected, elapsed = decision(engine, now, threshold)
        differences = compare(expected, result)
        failed |= bool(differences)
        audit = dict(source=digest, model=MODEL, input_sha256=inputs.hexdigest(),
                     bar_close_ms=close, decision_ms=now, scores=result["scores"],
                     cb_active=result["cb_active"], cb_blocked_until_ms=result["cb_blocked_until_ms"],
                     triggered=result["breaker"]["triggered"], conditioned=result["conditioned"],
                     python_ns=elapsed, rust_ns=result["decision_ns"],
                     decision_ns=result["decision_ns"], mismatches=differences)
        print(json.dumps(audit, allow_nan=False), flush=True)
    if count < WARMUP:
        raise ValueError("incomplete warm-up")
    child.stdin.close()
    if child.wait(timeout=60) != 0 or child.stdout.read(1):
        raise ValueError("failed child or surplus Rust output")
    return int(failed)


def timeout(*_):
    raise TimeoutError("Rust shadow I/O timeout")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    signal.signal(signal.SIGALRM, timeout)
    with tempfile.TemporaryDirectory() as tmp:
        engine, digest = oracle(args.source, Path(tmp))
        with subprocess.Popen([args.binary.resolve()], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True, encoding="utf-8") as child:
            try:
                return stream(engine, digest, child, sys.stdin)
            finally:
                if child.poll() is None:
                    child.kill()


if __name__ == "__main__":
    raise SystemExit(main())
