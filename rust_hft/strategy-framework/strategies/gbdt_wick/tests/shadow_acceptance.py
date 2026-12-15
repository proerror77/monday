"""Join a closed Shadow run to Tokyo's observable, flat-position signal projection.

Use only archived confirmed bars [close_ms, symbol, OHLC+turnover, received_ms,
server_ms] and signal-only JSON lines. The caller must verify the collector,
comparator exit, runner identity and absence of trades independently. This checks
minute buckets, not identical scheduler instants, execution or cutover readiness.
"""
import argparse
import datetime as dt
import gzip
import hashlib
import json
import math
from pathlib import Path
import sys

MINUTE = 60_000
WARMUP = 1445
COOLDOWN = 60
TOKYO = "d19f0d3c0fa7b612cfd66505ed474600b93deb55a395c47ab2c1e7e2cc1f8be2"
MODEL = "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da"


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def frozen_symbols():
    root = Path(__file__).resolve().parents[4]
    raw = gzip.decompress((root / "shared/model-runtime/tests/fixtures/"
                           "strategy_b_gbdt_v2.json.gz").read_bytes())
    require(hashlib.sha256(raw).hexdigest() == MODEL, "model identity")
    return json.loads(raw)["symbols"]


def unique(fields):
    obj = dict(fields)
    require(len(fields) == len(obj), "duplicate field")
    return obj


def parse(line):
    require(line.endswith(b"\n"), "missing or truncated record")
    return json.loads(line, object_pairs_hook=unique)


def number(x):
    return type(x) in (int, float) and math.isfinite(x)


def valid_bar(row):
    if type(row) is not list or len(row) != 5 or not all(map(number, row)):
        return False
    o, h, low, c, tv = row
    return 0 < low <= min(o, c) <= max(o, c) <= h and tv >= 0


def observations(bars, signals, window):
    by_close = {}
    quotes = {}
    for line in bars:
        bar = parse(line)
        require(type(bar) is list and len(bar) == 5, "bad confirmed bar")
        t, symbol, row, rx, server = bar
        require(type(t) is int and t % MINUTE == 0, "bar time")
        if t in window:
            group = by_close.setdefault(t, {})
            require(symbol not in group and valid_bar(row), f"duplicate or invalid bar at {t}")
            require(type(rx) is int and type(server) is int and min(rx, server) >= t,
                    f"bar predates close at {t}")
            group[symbol] = (row, max(rx, server))
    for line in signals:
        signal = parse(line)
        stamp = dt.datetime.strptime(signal["ts_utc"], "%Y-%m-%dT%H:%M:%SZ")
        t = int(stamp.replace(tzinfo=dt.timezone.utc).timestamp()) // 60 * MINUTE
        if t in window:
            require(t not in quotes, f"ambiguous signal at {t}")
            quotes[t] = signal
    require(len(quotes) == len(by_close) == len(window), "missing signals or bars")
    return by_close, quotes


def projection(t, minute, result, symbols, bars, signal):
    now = minute["decision_ms"]
    require(set(bars) == set(symbols), f"incomplete universe at {t}")
    for symbol, row in zip(symbols, minute["rows"], strict=True):
        value, ready = bars[symbol]
        require(row == value and ready <= now, f"late or different {symbol} at {t}")
    require(type(signal["open_positions"]) is int and signal["open_positions"] == 0,
            f"unsupported position at {t}")
    q = minute["threshold"]
    scores = result["scores"]
    eligible = [not result["cb_active"] and score >= q for score in scores]
    conditioned = result["conditioned"]
    require(number(q) and 0 <= q <= 1 and number(conditioned["threshold"])
            and abs(q - conditioned["threshold"]) <= 1e-12
            and all(type(v) is bool for v in conditioned["eligible"])
            and eligible == conditioned["eligible"], f"eligibility mismatch at {t}")
    top = [dict(sym=sym, sleeve="bps_200__long_only", score=round(score, 4), thr=round(q, 4))
           for sym, score, ok in zip(symbols, scores, eligible, strict=True) if ok]
    # Tokyo rounds first and preserves frozen symbol order within a tie.
    top.sort(key=lambda x: -x["score"])
    require(signal["cb_active"] is result["cb_active"] and type(signal["n_armed"]) is int
            and signal["n_armed"] == len(top) and top[:5] == signal["top5"]
            and all(number(x["score"]) and number(x["thr"]) for x in signal["top5"]),
            f"Tokyo signal mismatch at {t}")
    return len(top)


def check(inputs, results, bars, signals, start, minutes):
    require(minutes > 0 and start >= MINUTE and start % MINUTE == 0, "invalid window")
    window = range(start, start + minutes * MINUTE, MINUTE)
    public, quotes = observations(bars, signals, window)
    symbols = frozen_symbols()
    header = inputs.readline()
    require(parse(header) == {"schema": "monday.strategy_b.features.v1", "symbols": symbols},
            "header or symbol order")
    digest = hashlib.sha256(header)
    previous = None
    blocked_until = matched = armed = visible_thresholds = 0
    for index, line in enumerate(inputs, 1):
        digest.update(line)
        minute = parse(line)
        t = minute["bar_close_ms"]
        now = minute.get("decision_ms", t)
        require(type(t) is int and t >= MINUTE and t % MINUTE == 0
                and (previous is None or t == previous + MINUTE)
                and type(now) is int and t <= now < t + MINUTE, "clock or history gap")
        previous = t
        require(len(minute["rows"]) == len(symbols) and all(map(valid_bar, minute["rows"])),
                f"invalid history at {t}")
        if index < WARMUP:
            continue
        r = parse(results.readline())
        require(r["source"] == TOKYO and r["model"] == MODEL and r["mismatches"] == []
                and r["input_sha256"] == digest.hexdigest()
                and type(r["bar_close_ms"]) is int and r["bar_close_ms"] == t
                and type(r["decision_ms"]) is int and r["decision_ms"] == now,
                f"unverified comparison at {t}")
        require(type(r["triggered"]) is bool and type(r["scores"]) is list
                and len(r["scores"]) == len(symbols)
                and all(number(x) and 0 <= x <= 1 for x in r["scores"]), f"bad scores at {t}")
        if r["triggered"]:
            blocked_until = now + COOLDOWN * MINUTE
        require(type(r["cb_blocked_until_ms"]) is int and r["cb_blocked_until_ms"] == blocked_until
                and r["cb_active"] is (now < blocked_until), f"breaker history mismatch at {t}")
        if t in window:
            require(index >= WARMUP + COOLDOWN, "insufficient breaker history")
            armed += projection(t, minute, r, symbols, public[t], quotes[t])
            visible_thresholds += bool(quotes[t]["top5"])
            matched += 1
    require(not results.readline() and matched == minutes, "incomplete or surplus results")
    return dict(scope="flat_position_conditioned_signals", first_close_ms=start,
                last_close_ms=window[-1], matched_minutes=matched, confirmed_bars=matched * len(symbols),
                armed=armed, threshold_visible_minutes=visible_thresholds,
                input_sha256=digest.hexdigest())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("input", "results", "signals", "bars"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--start-ms", required=True, type=int)
    parser.add_argument("--minutes", required=True, type=int)
    args = parser.parse_args()
    try:
        with (args.input.open("rb") as inputs, args.results.open("rb") as results,
              args.bars.open("rb") as bars, args.signals.open("rb") as signals):
            print(json.dumps(check(inputs, results, bars, signals, args.start_ms, args.minutes)))
    except (OSError, ValueError, TypeError, KeyError, OverflowError) as error:
        print(f"Rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
