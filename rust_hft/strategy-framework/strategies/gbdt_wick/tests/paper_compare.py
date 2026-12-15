"""Compare isolated Paper decisions against one of two reviewed Strategy B sources.

Usage: OMP_NUM_THREADS=1 python3 tests/paper_compare.py RUNNER.py PATH_TO_RUST_EXAMPLE
Requires the runner's own dependencies. Exits nonzero on any mismatch. No network loop.
"""
import argparse
import contextlib
import gzip
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import time
import types

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
MODEL = "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da"
SOURCES = {
    "d19f0d3c0fa7b612cfd66505ed474600b93deb55a395c47ab2c1e7e2cc1f8be2": "tokyo",
    "bd02a16ae352e75c9fd73ac50addcd8b0e3d289a748c78b75a95b235a634bb7c": "stable-sort",
}
SLEEVE = "bps_200__long_only"


def python_case(runner, case, model_path, state_dir):
    scorer = runner.FrozenStrategyBV2Scorer(model_path, MODEL)
    engine = runner.PaperPortfolioEngineV2(scorer, state_dir)
    if engine.symbols != case["symbols"]:
        raise ValueError("unexpected symbol order")
    for key in ("O", "H", "L", "C", "TV"):
        getattr(engine, key)[:, :1445] = case[key]
    engine.bar_len[:] = 1445
    engine.bid1[:] = 99.99
    engine.ask1[:] = 100.01
    now = case["ts_ms"]

    def evaluate():
        features, cb = engine._compute_features_and_breaker(case["depth_bps"], now)
        return features, cb, scorer.score_batch(features)

    features, breaker, scores = evaluate()
    start = time.perf_counter_ns()
    for _ in range(32):
        evaluate()
    elapsed = (time.perf_counter_ns() - start) // 32
    threshold = scorer.current_threshold(SLEEVE)
    engine.requote_all_symbols(now)
    bids, fills = [], []
    for idx, quotes in engine.armed_quotes.items():
        for q in quotes:
            bids.append([engine.symbols[idx], q["bid_px"], q["score"]])
            if len(fills) >= 3:
                continue
            entry = now + 250 + len(fills) * 1000
            engine.on_public_trade(idx, entry, 97.99, 1.0)
            if not fills:
                engine.on_public_trade(idx, entry + 250, 100.01, 1.0)
            elif len(fills) == 1:
                engine.bid1[idx], engine.ask1[idx] = 90.0, 90.02
                engine.on_public_trade(idx, entry + 500, 90.0, 1.0)
            else:
                engine.check_timeouts(entry + 3_600_250)
            record = json.loads((state_dir / "trades.jsonl").read_text().splitlines()[-1])
            fills.append(dict(symbol=record["symbol"], entry=record["fill_px"],
                              exit=record["exit_px"], reason=record["reason"],
                              q50=scorer.current_threshold(SLEEVE)))
    return dict(name=case["name"], features=features, scores=scores, breaker=breaker,
                threshold=threshold, bids=bids, fills=fills, ns_per_batch=elapsed)


def compare(py, rust):
    mismatches = []
    for key, tolerance in (("features", 1e-5), ("scores", 1e-12), ("threshold", 1e-12)):
        a = np.asarray(py[key])
        b = np.asarray(rust[key], dtype=a.dtype)
        if a.shape != b.shape:
            raise ValueError(f"unexpected {key} shape")
        if not np.allclose(a, b, atol=tolerance, rtol=0):
            mismatches.append(dict(field=key, max_error=float(np.abs(a - b).max()),
                                   indices=np.argwhere(np.abs(a - b) > tolerance).tolist()))
    if py["breaker"] != rust["breaker"] or py["name"] != rust["name"]:
        mismatches.append("breaker or scenario identity")
    for key in ("bids", "fills"):
        if len(py[key]) != len(rust[key]):
            mismatches.append(key + " count")
            continue
        for p, r in zip(py[key], rust[key]):
            if key == "bids":
                same = p[0] == r[0] and np.allclose(p[1:], r[1:], atol=1e-12, rtol=0)
            else:
                same = (p["symbol"] == r["symbol"] and p["reason"] == r["reason"]
                        and all(abs(p[k] - r[k]) <= 1e-12 for k in ("entry", "exit", "q50")))
            if not same:
                mismatches.append({key: [p, r]})
    return dict(name=py["name"], python_ns=py["ns_per_batch"], rust_ns=rust["ns_per_batch"],
                bids=len(py["bids"]), fills=len(py["fills"]), mismatches=mismatches)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("example", type=Path)
    parser.add_argument("--pairs", type=int, default=1)
    parser.add_argument("--cases", type=Path,
                        default=ROOT / "tests/fixtures/strategy_b_v2_layer1_golden_fixtures.json.gz")
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("pairs must be positive")
    source = args.source.read_bytes()
    digest = hashlib.sha256(source).hexdigest()
    if digest not in SOURCES:
        parser.error("unreviewed Python source")
    runner = types.ModuleType("paper_oracle")
    exec(compile(source, str(args.source), "exec"), runner.__dict__)
    cases = args.cases
    model = ROOT.parents[2] / "shared/model-runtime/tests/fixtures/strategy_b_gbdt_v2.json.gz"
    frozen = json.loads(gzip.decompress(model.read_bytes()))
    packet = json.loads(gzip.decompress(cases.read_bytes()))
    scenarios = packet["scenarios"]
    if (packet["model_sha256"] != MODEL or packet["feature_names"] != frozen["feature_names"]
            or not scenarios):
        parser.error("unexpected model identity, features or empty input")
    names = set()
    for row in scenarios:
        name = row["name"]
        if (not isinstance(name, str) or not name.strip() or name in names
                or row["symbols"] != frozen["symbols"] or row["depth_bps"] != 200
                or not isinstance(row["ts_ms"], int) or row["ts_ms"] % 60_000):
            parser.error("invalid case identity, symbol order, depth or close time")
        names.add(name)
        for key in ("O", "H", "L", "C", "TV"):
            values = np.asarray(row[key], dtype=np.float64)
            if values.shape != (36, 1445) or not np.isfinite(values).all():
                parser.error(f"{name} requires 36 x 1445 finite {key} values")
    failed = False
    for pair in range(args.pairs):
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            model_path = Path(tmp) / "model.json"
            model_path.write_bytes(gzip.decompress(model.read_bytes()))
            for impl in ("python", "rust")[::(-1)**pair]:
                if impl == "python":
                    py = [python_case(runner, case, model_path, Path(tmp) / str(i))
                          for i, case in enumerate(scenarios)]
                else:
                    rust = json.loads(subprocess.check_output([args.example, cases]))
                    if rust["model_sha256"] != MODEL:
                        raise ValueError("model mismatch")
        results = [compare(a, b) for a, b in zip(py, rust["scenarios"], strict=True)]
        failed |= any(row["mismatches"] for row in results)
        print(json.dumps(dict(pair=pair, source=digest, model=MODEL,
                              cases_sha256=hashlib.sha256(cases.read_bytes()).hexdigest(),
                              numpy=np.__version__, lightgbm=runner.lgb.__version__, results=results)))
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
