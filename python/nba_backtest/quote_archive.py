"""Offline NBA quotes. Use the collector's frame hash to join to Foundry evidence."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from .settlement import iter_verified_snapshots
from .spec import SPEC_VERSION

SCHEMA = "monday.nba_quote_archive.v1"
COLUMNS = {
    "frame_no": "BIGINT", "captured_ms": "BIGINT", "frame_sha256": "VARCHAR",
    "status": "VARCHAR", "game_index": "BIGINT", "market_ref": "VARCHAR", "token_id": "VARCHAR",
    "clock_window": "VARCHAR", "accepting_orders": "BOOLEAN", "settled": "BOOLEAN",
    "bid": "DOUBLE", "ask": "DOUBLE", "mid": "DOUBLE",
    "kalshi_event": "VARCHAR", "kalshi_mid": "DOUBLE", "sportsbook_prob": "DOUBLE",
}


def _engine():
    # Only this offline tool needs DuckDB. Never open a shared database file.
    import duckdb

    return duckdb.connect(":memory:", config={"threads": 1, "memory_limit": "256MB"})


def _sha(path: Path) -> str:
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def _hex(value: str) -> str:
    if not re.fullmatch("[a-f0-9]{64}", value):
        raise ValueError("Expected a SHA-256 digest")
    return value


def _publish(src: Path, target: Path) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.link(src, target)
    except FileExistsError:
        if target.is_symlink() or _sha(target) != _sha(src):
            raise ValueError(f"Conflicting archive file {target.name}")


def _price(report: dict, key: str) -> float | None:
    value = report.get(key)
    if value is None:
        return None
    if type(value) not in (float, int) or not math.isfinite(value) or not 0 <= value <= 1:
        raise ValueError(f"Invalid probability in {key}")
    return float(value)


def quote_rows(frame: dict, number: int) -> list[dict]:
    """Keep gaps and both sides. Exclude execution, account and error details."""
    if frame["spec_version"] != SPEC_VERSION or not isinstance(frame["games"], list):
        raise ValueError("Expected an NBA collector frame")
    base = dict(frame_no=number, captured_ms=frame["captured_utc_ms"], frame_sha256=frame["frame_sha256"])
    if frame.get("acquisition_error") is not None:
        if frame["games"]:
            raise ValueError("Ambiguous failed frame with quotes")
        return [dict(base, status="acquisition_error")]
    if not frame["games"]:
        return [dict(base, status="empty")]
    rows = []
    seen = {}
    for index, game in enumerate(frame["games"]):
        for side in ("away", "home"):
            report = game[side + "_report"]
            team = game[side + "_team"]
            key = f"src:market:polymarket:{game['poly_slug']}:{team}"
            if not team or not game["poly_slug"] or report["team"] != team:
                raise ValueError("Invalid market identity")
            status = "observed"
            if key in seen:
                status = "ambiguous_market"
                rows[seen[key]]["status"] = status
            seen[key] = len(rows)
            bid, ask = _price(report, "poly_best_bid"), _price(report, "poly_best_ask")
            mid = None
            if bid is not None and ask is not None and 0 < bid < ask < 1:
                mid = _price(report, "poly_mid")
                if mid is None:
                    mid = 0.5 * (bid + ask)
            rows.append(dict(
                base, status=status, game_index=index, market_ref=key, token_id=report["token_id"],
                clock_window=game["clock_window"], accepting_orders=game["poly_accepting_orders"],
                settled=game["poly_venue_settled"], bid=bid, ask=ask, mid=mid,
                kalshi_event=game.get("kalshi_event_ticker"), kalshi_mid=_price(report, "kalshi_mid"),
                sportsbook_prob=_price(report, "sportsbook_prob"),
            ))
    return rows


def _partition(db, source: Path, day: str) -> dict:
    out = source.with_suffix(".parquet")
    db.execute(f"""CREATE OR REPLACE TEMP TABLE quotes AS
        SELECT * FROM read_json(?, format='newline_delimited', columns={COLUMNS})
        ORDER BY frame_no, market_ref, game_index""", [str(source)])
    db.execute("COPY quotes TO ? (FORMAT PARQUET, COMPRESSION ZSTD)", [str(out)])
    # Compare every typed field including multiplicity and nulls before publishing.
    diff = db.execute("""WITH stored AS (FROM read_parquet(?))
        SELECT count(*) FROM (
          (FROM quotes EXCEPT ALL FROM stored) UNION ALL
          (FROM stored EXCEPT ALL FROM quotes)
        )""", [str(out)]).fetchone()[0]
    if diff:
        raise ValueError("Parquet readback mismatch")
    first, last, frames, markets, errors, empty, ambiguous = db.execute("""
        SELECT min(captured_ms), max(captured_ms), count(distinct frame_no), count(market_ref),
               countif(status='acquisition_error'), countif(status='empty'),
               countif(status='ambiguous_market') FROM quotes
    """).fetchone()
    digest = _sha(out)
    source.unlink()
    return dict(day=day, sha256=digest, first_ms=first, last_ms=last, frames=frames,
                market_rows=markets, acquisition_errors=errors, empty_frames=empty, ambiguous_rows=ambiguous)


def seal(snapshots: Path, root: Path, tail_sha256: str) -> Path:
    """Seal a prefix ending at an independently recorded ledger watermark."""
    _hex(tail_sha256)
    root.mkdir(parents=True, exist_ok=True)
    parts = []
    last = 0
    with TemporaryDirectory(dir=root) as tmp, _engine() as db:
        work = Path(tmp)
        day = None
        writer = None
        try:
            for n, frame in enumerate(iter_verified_snapshots(snapshots), 1):
                ts = frame["captured_utc_ms"]
                if type(ts) is not int or ts <= 0 or ts < last:
                    raise ValueError("Invalid or regressing collector clock")
                last = ts
                utc_day = datetime.fromtimestamp(ts // 1000, timezone.utc).date().isoformat()
                if utc_day != day:
                    if writer is not None:
                        writer.close()
                        parts.append(_partition(db, Path(writer.name), day))
                    day = utc_day
                    writer = (work / (day + ".ndjson")).open("x", encoding="utf-8")
                for row in quote_rows(frame, n):
                    writer.write(json.dumps(row, allow_nan=False) + "\n")
                if frame["frame_sha256"] == tail_sha256:
                    break
            else:
                raise ValueError("Collector ledger watermark absent from verified chain")
        finally:
            if writer is not None:
                writer.close()
        parts.append(_partition(db, Path(writer.name), day))
        for part in parts:
            _publish(work / (part["day"] + ".parquet"),
                     root / part["day"] / (part["sha256"] + ".parquet"))
        receipt = dict(schema=SCHEMA, tail_sha256=tail_sha256, frame_count=n, parts=parts)
        manifest = work / "manifest.json"
        manifest.write_text(json.dumps(receipt, sort_keys=True, indent=2) + "\n", encoding="utf-8")
        target = root / (_sha(manifest) + ".json")
        _publish(manifest, target)
        return target


def frame_at(manifest: Path, as_of_ms: int, max_age_ms: int) -> dict[str, Any]:
    """Return one observed frame at collector time. A gap supersedes older quotes."""
    blob = manifest.read_bytes()
    if hashlib.sha256(blob).hexdigest() != _hex(manifest.stem):
        raise ValueError("Invalid manifest digest")
    receipt = json.loads(blob)
    parts = receipt["parts"]
    if receipt["schema"] != SCHEMA or not parts or max_age_ms < 0:
        raise ValueError("Invalid quote archive request")
    if not parts[0]["first_ms"] <= as_of_ms <= parts[-1]["last_ms"]:
        raise ValueError("Requested time outside the archived interval")
    part = next(p for p in reversed(parts) if p["first_ms"] <= as_of_ms)
    day = datetime.fromtimestamp(part["first_ms"] // 1000, timezone.utc).date().isoformat()
    digest = _hex(part["sha256"])
    path = manifest.parent / day / (digest + ".parquet")
    if day != part["day"] or path.is_symlink() or _sha(path) != digest:
        raise ValueError("Invalid partition digest or date")
    with _engine() as db:
        result = db.execute("""WITH visible AS (
                SELECT * FROM read_parquet(?) WHERE captured_ms <= ?
            ) SELECT * FROM visible WHERE frame_no = (SELECT max(frame_no) FROM visible)
              ORDER BY market_ref""", [str(path), as_of_ms])
        names = [col[0] for col in result.description]
        rows = [dict(zip(names, row)) for row in result.fetchall()]
    if not rows or as_of_ms - rows[0]["captured_ms"] > max_age_ms:
        raise ValueError("Missing or stale collector frame")
    head = rows[0]
    conflicts = sorted({r["market_ref"] for r in rows if r["status"] == "ambiguous_market"})
    return dict(status="ambiguous_market" if conflicts else head["status"],
                captured_ms=head["captured_ms"], frame_sha256=head["frame_sha256"],
                excluded_markets=conflicts, quotes=[r for r in rows if r["status"] == "observed"])


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(required=True, dest="mode")
    build = modes.add_parser("seal")
    build.add_argument("--snapshots", required=True, type=Path)
    build.add_argument("--output", required=True, type=Path)
    build.add_argument("--tail-sha256", required=True)
    read = modes.add_parser("at")
    read.add_argument("--manifest", required=True, type=Path)
    read.add_argument("--as-of-ms", required=True, type=int)
    read.add_argument("--max-age-ms", required=True, type=int)
    args = parser.parse_args()
    if args.mode == "seal":
        print(seal(args.snapshots, args.output, args.tail_sha256))
    else:
        print(json.dumps(frame_at(args.manifest, args.as_of_ms, args.max_age_ms), allow_nan=False))


if __name__ == "__main__":
    main()
