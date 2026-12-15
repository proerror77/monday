"""Offline restart drill for a reviewed paper_shadow binary. Never starts Paper."""
import argparse
import hashlib
import json
from pathlib import Path
import signal
import subprocess
import tempfile
import time

MODEL = "409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da"
PAPER = "d19f0d3c0fa7b612cfd66505ed474600b93deb55a395c47ab2c1e7e2cc1f8be2"
MINUTE = 60_000
WARM = 1445
COOLDOWN = 60
KEEP = WARM + COOLDOWN
FOLLOW = 2


def pinned(path, expected):
    raw = path.read_bytes()
    if hashlib.sha256(raw).hexdigest() != expected:
        raise ValueError(f"artifact mismatch: {path.name}")
    return raw


def journal(raw):
    lines = raw.splitlines(keepends=True)
    if len(lines) <= 1 + KEEP + FOLLOW or not raw.endswith(b"\n"):
        raise ValueError("insufficient or torn journal")
    # The Rust runner validates the complete stream including every bar.
    start = json.loads(lines[1])["bar_close_ms"]
    for i, line in enumerate(lines[1:]):
        if json.loads(line)["bar_close_ms"] != start + i * MINUTE:
            raise ValueError("nonconsecutive journal")
    return lines


def canonical(value):
    return json.dumps(value, sort_keys=True, allow_nan=False, separators=(",", ":")).encode()


def validate(lines, output):
    records = output.splitlines()
    if len(records) != len(lines) - WARM + 1 or not output.endswith(b"\n"):
        raise ValueError("wrong number of decisions or torn output")
    meta = json.loads(records[0])
    if (meta["schema"] != "monday.strategy_b.shadow.v1" or meta["model_sha256"] != MODEL
            or meta["symbols"] != json.loads(lines[0])["symbols"]
            or meta["warmup_bars"] != WARM or meta["cb_cooldown_ms"] != COOLDOWN * MINUTE
            or meta["initial_cb_blocked_until_ms"] != 0):
        raise ValueError("shadow contract mismatch")
    decisions = []
    for line, value in zip(lines[WARM:], records[1:], strict=True):
        bar, row = json.loads(line), json.loads(value)
        close = bar["bar_close_ms"]
        if row["bar_close_ms"] != close or row["decision_ms"] != bar.get("decision_ms", close):
            raise ValueError("misaligned decision")
        del row["decision_ns"]
        decisions.append(canonical(row))
    return meta, decisions


def replay(binary, lines):
    source = b"".join(lines)
    start = time.perf_counter_ns()
    proc = subprocess.run([binary], cwd=binary.parent, input=source, stdout=subprocess.PIPE,
                          timeout=60, check=True)
    elapsed = time.perf_counter_ns() - start
    return validate(lines, proc.stdout), elapsed


def kill_at_checkpoint(binary, prefix):
    """Keep stdin open until the last decision flush. Kill only this new child."""
    def timeout(*_):
        raise TimeoutError("stalled isolated shadow")

    old = signal.signal(signal.SIGALRM, timeout)
    try:
        with subprocess.Popen([binary], cwd=binary.parent, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as child:
            try:
                signal.alarm(60)
                child.stdin.write(b"".join(prefix[:WARM]))
                child.stdin.flush()
                records = [child.stdout.readline()]
                for line in prefix[WARM:]:
                    child.stdin.write(line)
                    child.stdin.flush()
                    records.append(child.stdout.readline())
            finally:
                signal.alarm(0)
                child.kill()
                child.wait(timeout=10)
            if child.returncode != -signal.SIGKILL:
                raise RuntimeError("shadow exited before the checkpoint kill")
    finally:
        signal.signal(signal.SIGALRM, old)
    return validate(prefix, b"".join(records))


def retained_history(checkpoint):
    close = checkpoint["bar_close_ms"]
    deadline = checkpoint["cb_blocked_until_ms"]
    if deadline == 0:
        return KEEP
    # Even an expired deadline is an observed field. Recover its last trigger
    # from the verified prefix and include enough history to recompute it.
    trigger = deadline - COOLDOWN * MINUTE
    if trigger < MINUTE or trigger > checkpoint["decision_ms"]:
        raise ValueError("impossible trigger clock")
    age = (close - trigger // MINUTE * MINUTE) // MINUTE
    return WARM + max(COOLDOWN, age)


def drill(binary, lines, pairs):
    (meta, expected), _ = replay(binary, lines)
    killed = kill_at_checkpoint(binary, lines[:-FOLLOW])
    if killed != (meta, expected[:-FOLLOW]):
        raise ValueError("pre-crash decisions diverged")

    keep = retained_history(json.loads(killed[1][-1]))
    if keep + FOLLOW >= len(lines):
        raise ValueError("insufficient history for the checkpoint trigger")
    suffix = [lines[0], *lines[-(keep + FOLLOW):]]
    final = expected[-(FOLLOW + 1):]
    variants = {"full": lines, "bounded": suffix}
    samples = []
    for i in range(pairs + 1):  # Exclude one warm pair.
        for name in list(variants)[::(-1)**i]:
            (header, actual), elapsed = replay(binary, variants[name])
            reference = expected if name == "full" else final
            if header != meta or actual[-len(reference):] != reference:
                raise ValueError(f"{name} restart differs from uninterrupted shadow")
            if i:
                samples.append(dict(pair=i, variant=name, restart_ns=elapsed))
    return dict(checkpoint_ms=json.loads(final[0])["bar_close_ms"],
                compared_decisions=len(final), prefix_decisions=len(killed[1]),
                checkpoint_deadline_ms=json.loads(final[0])["cb_blocked_until_ms"],
                full_bars=len(lines)-1, bounded_bars=len(suffix)-1,
                decisions_sha256=hashlib.sha256(b"\n".join(final)).hexdigest(),
                samples=samples)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "journal", "paper-source", "paper-model"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--binary-sha256", required=True)
    parser.add_argument("--journal-sha256", required=True)
    args = parser.parse_args()
    pinned(args.paper_source, PAPER)
    pinned(args.paper_model, MODEL)
    lines = journal(pinned(args.journal, args.journal_sha256))
    with tempfile.TemporaryDirectory() as directory:
        binary = Path(directory).resolve() / "paper_shadow"
        binary.write_bytes(pinned(args.binary, args.binary_sha256))
        binary.chmod(0o500)
        result = drill(binary, lines, 7)
    print(json.dumps(dict(scope="offline_shadow_restart_only", switch_authorized=False,
                          binary_sha256=args.binary_sha256, journal_sha256=args.journal_sha256,
                          rollback_source_sha256=PAPER, model_sha256=MODEL, **result)))


if __name__ == "__main__":
    main()
