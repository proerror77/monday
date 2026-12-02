#!/usr/bin/env python3
"""
Monday Lite v3 Single-Command End-to-End Pipeline Orchestrator (`run_pipeline.py`).

Driven strictly by one TOML spec (`experiment.toml`):
  1. Downloads missing Bybit public `ob200.data.zip` + `trades.csv.gz` + causal `5m OI / 1m Basis / Funding`
  2. Runs Pure-Rust `monday_lab_extract` to build ONLY `dev_36f.bin.gz` (Holdout NEVER leaves host!)
  3. Runs `train_colab_gpu.py` on Colab GPU (uploads <35MB chunks, downloads `model_bundle.json`, auto-stops VM)
  4. Runs Pure-Rust `monday_lab_gate` across ALL Sealed Holdout days (`12ms/25ms/50ms + 100% Taker`)
     and appends the automated 7-Gate `PROMOTE / REJECT` verdict to `ledger.jsonl`.
"""

import argparse
import concurrent.futures
import glob
import json
import os
import shutil
import subprocess
import time
import tomllib
import urllib.request

LEAD_MAP = {
    "SOXLUSDT": "NVDAUSDT", "SOXSUSDT": "SOXLUSDT", "SNXXUSDT": "NVDAUSDT",
    "SNDKUSDT": "SOXLUSDT", "NVDAUSDT": "SOXLUSDT", "ANTUSDT": "NVDAUSDT",
    "MSTRUSDT": "BTCUSDT", "KORUUSDT": "BTCUSDT",
}


def download_file(url: str, dst: str) -> bool:
    if os.path.exists(dst) and os.path.getsize(dst) > 256:
        return True
    tmp = dst + ".tmp"
    for _ in range(3):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "monday-lab/0.3"})
            with urllib.request.urlopen(req, timeout=45) as r, open(tmp, "wb") as w:
                shutil.copyfileobj(r, w)
            if os.path.getsize(tmp) > 256:
                os.replace(tmp, dst)
                return True
        except Exception:
            time.sleep(1.5)
    if os.path.exists(tmp):
        os.remove(tmp)
    return False


def fetch_bybit_oi_basis(sym: str, start_ms: int, end_ms: int, out_path: str):
    if os.path.exists(out_path) and os.path.getsize(out_path) > 512:
        # Check if coverage already spans [start_ms, end_ms]
        try:
            d = json.load(open(out_path))
            if d.get("oi_5m") and d["oi_5m"][0][0] <= start_ms + 600_000 and d["oi_5m"][-1][0] >= end_ms - 600_000:
                return
        except Exception:
            pass

    def paged_get(url_fn):
        pts = {}
        cursor_end = end_ms
        for _ in range(80):
            url = url_fn(cursor_end)
            try:
                resp = json.loads(urllib.request.urlopen(url, timeout=15).read())
            except Exception:
                time.sleep(0.5)
                continue
            rows = resp.get("result", {}).get("list", [])
            if not rows:
                break
            min_ts = cursor_end
            for r in rows:
                if isinstance(r, dict):
                    ts = int(r.get("timestamp") or r.get("fundingRateTimestamp"))
                    val = float(r.get("openInterest") or r.get("fundingRate"))
                else:
                    ts = int(r[0])
                    val = float(r[4]) * 10_000.0  # premium index close -> bps
                pts[ts] = val
                if ts < min_ts:
                    min_ts = ts
            if min_ts <= start_ms or min_ts == cursor_end:
                break
            cursor_end = min_ts - 1
            time.sleep(0.06)
        return sorted([float(k), float(v)] for k, v in pts.items())

    oi_5m = paged_get(lambda e: f"https://api.bybit.com/v5/market/open-interest?category=linear&symbol={sym}&intervalTime=5min&endTime={e}&limit=200")
    prem_1m = paged_get(lambda e: f"https://api.bybit.com/v5/market/premium-index-price-kline?category=linear&symbol={sym}&interval=1&end={e}&limit=1000")
    fund = paged_get(lambda e: f"https://api.bybit.com/v5/market/funding/history?category=linear&symbol={sym}&endTime={e}&limit=200")
    fund_bps = [[t, v * 10_000.0] for t, v in fund]
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump({"symbol": sym, "oi_5m": oi_5m, "premium_1m_bps": prem_1m, "funding_bps": fund_bps}, f)
    print(f"  [OI/BASIS] {sym:12s} | oi_5m={len(oi_5m)} prem_1m={len(prem_1m)} fund={len(fund_bps)}", flush=True)


def prepare_market_data(spec: dict, data_dir: str, oi_dir: str):
    os.makedirs(data_dir, exist_ok=True)
    os.makedirs(oi_dir, exist_ok=True)
    all_days = sorted(set(spec["train_days"] + spec["val_days"] + spec["holdout_days"]))
    syms = list(spec["symbols"])
    lead_syms = {LEAD_MAP.get(s, "BTCUSDT") for s in syms}
    all_trade_syms = sorted(set(syms) | lead_syms)

    # Instrument tickSize JSONs
    for s in syms:
        dst = os.path.join(data_dir, f"{s}_instrument.json")
        download_file(f"https://api.bybit.com/v5/market/instruments-info?category=linear&symbol={s}", dst)

    # Parallel download of ob200 + trades
    jobs = []
    for d in all_days:
        for s in syms:
            jobs.append((f"https://quote-saver.bycsi.com/orderbook/linear/{s}/{d}_{s}_ob200.data.zip", os.path.join(data_dir, f"{s}_{d}_ob200.zip")))
        for s in all_trade_syms:
            jobs.append((f"https://public.bybit.com/trading/{s}/{s}{d}.csv.gz", os.path.join(data_dir, f"{s}_{d}_trades.csv.gz")))

    print(f"[DATA] Ensuring {len(jobs)} market files across {len(all_days)} days ({all_days[0]}..{all_days[-1]})...", flush=True)
    ok_cnt = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as ex:
        futs = [ex.submit(download_file, u, p) for u, p in jobs]
        for fut in concurrent.futures.as_completed(futs):
            if fut.result():
                ok_cnt += 1
    print(f"[DATA] Ready: {ok_cnt}/{len(jobs)} files verified.", flush=True)

    # Backfill causal OI / Basis / Funding across full date span (-1 day margin for 30m lag!)
    import datetime as dt
    d0 = dt.datetime.strptime(all_days[0], "%Y-%m-%d").replace(tzinfo=dt.timezone.utc) - dt.timedelta(days=1)
    d1 = dt.datetime.strptime(all_days[-1], "%Y-%m-%d").replace(tzinfo=dt.timezone.utc) + dt.timedelta(days=1)
    start_ms, end_ms = int(d0.timestamp() * 1000), int(d1.timestamp() * 1000)
    for s in syms:
        fetch_bybit_oi_basis(s, start_ms, end_ms, os.path.join(oi_dir, f"{s}_oi_basis_funding.json"))


def run_colab_training(spec: dict, dev_bin: str, trainer_py: str, out_dir: str):
    session = f"mlab-{spec['experiment_id'][:16]}"
    tmp_chunk = os.path.join(out_dir, "_chunks")
    cfg_path = os.path.join(out_dir, "train_cfg.json")
    with open(cfg_path, "w", encoding="utf-8") as f:
        json.dump({
            "experiment_id": spec["experiment_id"],
            "arch": spec["arch"],
            "horizon_secs": spec["horizon_secs"],
            "seeds": spec["seeds"],
            "epochs": spec["epochs"],
            "maker_fee_bps": spec["maker_fee_bps"],
        }, f, indent=2)

    def run(cmd, timeout=900, check=True):
        env = os.environ.copy()
        env["COLAB_CLI_RETRIES"] = "0"
        p = subprocess.run(cmd, env=env, stdin=subprocess.DEVNULL, text=True, timeout=timeout)
        if check and p.returncode != 0:
            raise RuntimeError(f"Command failed ({p.returncode}): {' '.join(cmd)}")
        return p.returncode

    try:
        subprocess.run(["colab", "--auth=adc", "stop", "-s", session], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        allocated = None
        for gpu, to in (("L4", 45), ("T4", 60), ("A100", 45), ("T4", 90)):
            print(f"[COLAB] Requesting GPU={gpu} (timeout={to}s)...", flush=True)
            try:
                if run(["colab", "--auth=adc", "new", "-s", session, "--gpu", gpu], timeout=to, check=False) == 0:
                    allocated = gpu
                    break
            except subprocess.TimeoutExpired:
                subprocess.run(["colab", "--auth=adc", "stop", "-s", session], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if not allocated:
            raise RuntimeError("No Colab GPU allocated")
        print(f"[COLAB READY] gpu={allocated} session={session}", flush=True)

        shutil.rmtree(tmp_chunk, ignore_errors=True)
        os.makedirs(tmp_chunk, exist_ok=True)
        run(["split", "-b", "35m", dev_bin, os.path.join(tmp_chunk, "dev36_part_")])
        run(["colab", "--auth=adc", "upload", "-s", session, cfg_path, "/content/train_cfg.json"], timeout=120)
        for fp in sorted(glob.glob(os.path.join(tmp_chunk, "*"))):
            run(["colab", "--auth=adc", "upload", "-s", session, fp, f"/content/{os.path.basename(fp)}"], timeout=180)
        run(["colab", "--auth=adc", "exec", "-s", session, "--timeout", "1800", "-f", trainer_py], timeout=1860)
        for fn in ("model_bundle.json", "train_metrics.json"):
            run(["colab", "--auth=adc", "download", "-s", session, f"/content/{fn}", os.path.join(out_dir, fn)], timeout=180)
    finally:
        subprocess.run(["colab", "--auth=adc", "stop", "-s", session], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(tmp_chunk, ignore_errors=True)
        subprocess.run(["colab", "--auth=adc", "sessions"], stdin=subprocess.DEVNULL)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--spec", required=True)
    ap.add_argument("--work-dir", required=True)
    ap.add_argument("--bin-dir", required=True)
    ap.add_argument("--skip-download", action="store_true")
    ap.add_argument("--skip-train", action="store_true")
    args = ap.parse_args()

    spec = tomllib.load(open(args.spec, "rb"))
    exp_dir = os.path.join(args.work_dir, "runs", spec["experiment_id"])
    data_dir = os.path.join(args.work_dir, "market_data")
    oi_dir = os.path.join(args.work_dir, "oi_basis")
    ledger = os.path.join(args.work_dir, "ledger.jsonl")
    os.makedirs(exp_dir, exist_ok=True)

    if not args.skip_download:
        prepare_market_data(spec, data_dir, oi_dir)

    dev_days = spec["train_days"] + spec["val_days"]
    dev_bin = os.path.join(exp_dir, "dev_36f.bin.gz")
    if not args.skip_train:
        subprocess.run([
            os.path.join(args.bin_dir, "monday_lab_extract"),
            "--data-dir", data_dir,
            "--oi-dir", oi_dir,
            "--symbols", ",".join(spec["symbols"]),
            "--days", ",".join(dev_days),
            "--val-days", ",".join(spec["val_days"]),
            "--export-mtcn36", dev_bin,
            "--ic-audit-out", os.path.join(exp_dir, "dev_ic_audit.json"),
        ], check=True)
        trainer_py = os.path.join(os.path.dirname(os.path.abspath(__file__)), "train_colab_gpu.py")
        run_colab_training(spec, dev_bin, trainer_py, exp_dir)

    subprocess.run([
        os.path.join(args.bin_dir, "monday_lab_gate"),
        "--spec", args.spec,
        "--model-bundle", os.path.join(exp_dir, "model_bundle.json"),
        "--data-dir", data_dir,
        "--oi-dir", oi_dir,
        "--ledger", ledger,
        "--report-out", os.path.join(exp_dir, "gate_verdict.txt"),
    ], check=True)


if __name__ == "__main__":
    main()
