"""CLI entrypoint for read-only Polymarket quantitative strategy scanners & replays (ZERO REAL MONEY)."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from .crypto_vol_replay import replay_crypto_vol_tape
from .crypto_vol_surface import run_crypto_vol_surface_daemon, scan_live_crypto_vol_surface
from .shock_gated_mm import replay_combinatorial_tape_mm, replay_nba_tape_mm


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python -m python.polymarket_strategies.cli",
        description="Monday Read-Only Polymarket Volatility Surface & Shock-Gated MM Suite (SHADOW_ONLY_ZERO_REAL_MONEY)",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_scan = sub.add_parser("crypto-vol-scan", help="Scan live Polymarket BTC/ETH digital & one-touch markets vs Deribit surface")
    p_scan.add_argument("--assets", default="BTC,ETH", help="Comma-separated Deribit assets (default: BTC,ETH)")
    p_scan.add_argument("--clip-shares", type=float, default=25.0)
    p_scan.add_argument("--output-json", default=None)

    p_daemon = sub.add_parser("crypto-vol-daemon", help="Run read-only hash-chained Deribit x Polymarket surface recorder daemon")
    p_daemon.add_argument("--state-dir", required=True)
    p_daemon.add_argument("--status-json", default=None)
    p_daemon.add_argument("--assets", default="BTC,ETH")
    p_daemon.add_argument("--interval-secs", type=int, default=60)
    p_daemon.add_argument("--shock-interval-secs", type=int, default=10)
    p_daemon.add_argument("--shock-hold-secs", type=int, default=300)
    p_daemon.add_argument("--max-cycles", type=int, default=None)

    p_rep = sub.add_parser("crypto-vol-replay", help="Replay hash-chained crypto vol surface tape for strict-PIT 0-fee Maker markouts")
    p_rep.add_argument("--tape", required=True)
    p_rep.add_argument("--min-edge-bps", type=float, default=150.0)
    p_rep.add_argument("--quote-ttl-secs", type=float, default=300.0)
    p_rep.add_argument("--clip-shares", type=float, default=25.0)
    p_rep.add_argument("--min-samples", type=int, default=20)
    p_rep.add_argument("--output-json", default=None)

    p_mm_nba = sub.add_parser("mm-replay-nba", help="Replay Shock-Gated AS Market Maker vs Naive MM on NBA L2 tape")
    p_mm_nba.add_argument("--tape", required=True)
    p_mm_nba.add_argument("--clip-shares", type=float, default=25.0)
    p_mm_nba.add_argument("--jump-cancel-bps", type=float, default=250.0)
    p_mm_nba.add_argument("--output-json", default=None)

    p_mm_comb = sub.add_parser("mm-replay-combinatorial", help="Replay Shock-Gated AS Market Maker vs Naive MM on combinatorial L2 snapshots")
    p_mm_comb.add_argument("--snapshots", required=True)
    p_mm_comb.add_argument("--clip-shares", type=float, default=25.0)
    p_mm_comb.add_argument("--jump-cancel-bps", type=float, default=150.0)
    p_mm_comb.add_argument("--max-frames", type=int, default=None)
    p_mm_comb.add_argument("--output-json", default=None)

    args = parser.parse_args(argv)
    if args.cmd == "crypto-vol-scan":
        assets = tuple(a.strip().upper() for a in args.assets.split(",") if a.strip())
        res = scan_live_crypto_vol_surface(assets=assets, clip_shares=args.clip_shares)
    elif args.cmd == "crypto-vol-daemon":
        assets = tuple(a.strip().upper() for a in args.assets.split(",") if a.strip())
        res = run_crypto_vol_surface_daemon(
            state_dir=args.state_dir,
            status_json=args.status_json,
            assets=assets,
            interval_secs=args.interval_secs,
            shock_interval_secs=args.shock_interval_secs,
            shock_hold_secs=args.shock_hold_secs,
            max_cycles=args.max_cycles,
        )
    elif args.cmd == "crypto-vol-replay":
        res = replay_crypto_vol_tape(
            args.tape,
            min_edge_bps=args.min_edge_bps,
            quote_ttl_secs=args.quote_ttl_secs,
            clip_shares=args.clip_shares,
            min_samples=args.min_samples,
        )
    elif args.cmd == "mm-replay-nba":
        res = replay_nba_tape_mm(args.tape, clip_shares=args.clip_shares, jump_cancel_bps=args.jump_cancel_bps)
    else:
        res = replay_combinatorial_tape_mm(
            args.snapshots,
            clip_shares=args.clip_shares,
            jump_cancel_bps=args.jump_cancel_bps,
            max_frames=args.max_frames,
        )

    out_text = json.dumps(res, indent=2, sort_keys=True)
    if getattr(args, "output_json", None):
        out_p = Path(args.output_json)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(out_text + "\n", encoding="utf-8")
    print(out_text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
