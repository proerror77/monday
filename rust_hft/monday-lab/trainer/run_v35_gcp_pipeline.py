#!/usr/bin/env python3
"""
Monday Lite v3.5 End-to-End 46-Factor Live-Collector Pipeline Orchestrator (`run_v35_gcp_pipeline.py`).

Driven strictly by one TOML spec (e.g. `experiments/exp006_crypto_v35_46f.toml`):
  Stage 1 (Ephemeral GCP `monday-research-lab-2026`, `asia-northeast1-a`, `e2-standard-16`):
    - Streams specified Dev dates (`train_days + val_days`) from Tokyo collector (`the Tokyo collector host:/data/market_raw`)
      via binary-safe `ssh -T` (read-only, zero CPU load on collector) OR reads from `--gcs-bucket` if pre-synced.
    - Runs Pure-Rust `monday_lab_extract_v35` -> `dev_46f.bin.gz` (`MTCN0046`) + `v35_46f_ic_audit.json`.
    - Pulls `<30MB` chunks + IC audit back and unconditionally deletes the Stage-1 GCP VM.
  Stage 2 (Colab GPU `T4/L4`):
    - Uploads `dev46_part_*` chunks + `train_cfg.json`, runs `train_colab_gpu.py` (46F Siamese GRU/TCN Ensemble).
    - Downloads `model_bundle.json` + `train_metrics.json`, cleans local chunks, stops ONLY our Colab session.
  Stage 3 (Ephemeral GCP `monday-research-lab-2026`, `asia-northeast1-a`, `e2-standard-16`):
    - Streams ONLY unseen `holdout_days` from collector -> runs Pure-Rust `monday_lab_gate_v35`
      (`12ms / 25ms / 50ms + 100% Taker`, automated 7-Gate `PROMOTE / REJECT` + `ledger.jsonl`).
    - Pulls `gate_verdict.txt` + `ledger.jsonl` and unconditionally deletes the Stage-3 GCP VM.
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

DEFAULT_PROJECT = "monday-research-lab-2026"
DEFAULT_ZONE = "asia-northeast1-a"
DEFAULT_MACHINE = "e2-standard-16"
DEFAULT_COLLECTOR = "root@the Tokyo collector host"

SSH_FLAGS = [
    "--ssh-flag=-o ServerAliveInterval=20",
    "--ssh-flag=-o ServerAliveCountMax=6",
    "--ssh-flag=-o StrictHostKeyChecking=no",
]


def sh(cmd, check=True, timeout=None):
    print(f"[CMD] {' '.join(cmd)}", flush=True)
    return subprocess.run(cmd, check=check, timeout=timeout, stdin=subprocess.DEVNULL)


def create_gcp_vm(vm_name: str, project: str, zone: str, machine: str) -> str:
    sh([
        "gcloud", "compute", "instances", "create", vm_name,
        f"--project={project}", f"--zone={zone}",
        f"--machine-type={machine}",
        "--image-family=debian-12", "--image-project=debian-cloud",
        "--boot-disk-size=100GB", "--boot-disk-type=pd-balanced",
        "--quiet",
    ], timeout=180)
    t0 = time.time()
    while time.time() - t0 < 150:
        r = subprocess.run(
            ["gcloud", "compute", "ssh", vm_name, f"--project={project}", f"--zone={zone}",
             *SSH_FLAGS, "--command", "echo READY"],
            capture_output=True, text=True, timeout=30,
        )
        if r.returncode == 0 and "READY" in r.stdout:
            ip = subprocess.check_output(
                ["gcloud", "compute", "instances", "describe", vm_name,
                 f"--project={project}", f"--zone={zone}",
                 "--format=get(networkInterfaces[0].accessConfigs[0].natIP)"],
                text=True, timeout=30,
            ).strip()
            print(f"[GCP READY] {vm_name} ({ip}) in {time.time()-t0:.1f}s", flush=True)
            return ip
        time.sleep(4)
    raise RuntimeError(f"Timeout waiting for SSH on {vm_name}")


def delete_gcp_vm(vm_name: str, project: str, zone: str):
    print(f"[CLEANUP] Unconditionally deleting ephemeral GCP VM {vm_name}...", flush=True)
    subprocess.run(
        ["gcloud", "compute", "instances", "delete", vm_name,
         f"--project={project}", f"--zone={zone}", "--quiet"],
        check=False, timeout=180, stdin=subprocess.DEVNULL,
    )
    subprocess.run(
        ["gcloud", "compute", "instances", "list", f"--project={project}"],
        check=False, timeout=60, stdin=subprocess.DEVNULL,
    )


def gssh(vm_name: str, project: str, zone: str, remote_cmd: str, timeout=900):
    return sh([
        "gcloud", "compute", "ssh", vm_name,
        f"--project={project}", f"--zone={zone}",
        *SSH_FLAGS, "--command", remote_cmd,
    ], timeout=timeout)


def stream_days_to_gcp(collector: str, vm_ip: str, days: list[str], gce_user: str):
    """Binary-safe raw `ssh -T` pipe from Tokyo collector -> GCP VM (zero keys on GCP, zero collector CPU load)."""
    gce_key = os.path.expanduser("~/.ssh/google_compute_engine")
    day_args = " ".join(days)
    src_cmd = [
        "ssh", "-T", "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=20",
        "-o", "BatchMode=yes", collector,
        f"cd /data/market_raw && tar cf - {day_args} 2>/dev/null",
    ]
    dst_cmd = [
        "ssh", "-T", "-i", gce_key,
        "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=20",
        "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        f"{gce_user}@{vm_ip}",
        "mkdir -p /tmp/v35_raw && tar xf - -C /tmp/v35_raw",
    ]
    t0 = time.time()
    print(f"[STREAM] {collector}:/data/market_raw/{{{','.join(days)}}} -> {vm_ip}:/tmp/v35_raw ...", flush=True)
    p1 = subprocess.Popen(src_cmd, stdout=subprocess.PIPE)
    p2 = subprocess.Popen(dst_cmd, stdin=subprocess.PIPE)
    total = 0
    last_log = t0
    try:
        while True:
            buf = p1.stdout.read(256 * 1024)
            if not buf:
                break
            p2.stdin.write(buf)
            total += len(buf)
            now = time.time()
            if now - last_log >= 20.0:
                mb = total / (1024 * 1024)
                print(f"[STREAM] {mb:.1f} MB ({mb/max(now-t0,1e-3):.2f} MB/s)", flush=True)
                last_log = now
        p2.stdin.close()
        rc1, rc2 = p1.wait(timeout=60), p2.wait(timeout=60)
        if rc1 != 0 or rc2 != 0:
            raise RuntimeError(f"Stream pipe failed rc1={rc1} rc2={rc2}")
    finally:
        for p in (p1, p2):
            if p.poll() is None:
                p.kill()
    print(f"[STREAM DONE] {total/(1024*1024):.1f} MB in {time.time()-t0:.1f}s", flush=True)


def run_colab_v35(spec: dict, chunks_dir: str, trainer_py: str, out_dir: str):
    session = f"mlab-v35-{int(time.time()) % 10000}"
    cfg_path = os.path.join(out_dir, "train_cfg.json")
    with open(cfg_path, "w", encoding="utf-8") as f:
        json.dump(spec, f, indent=2)
    chunks = sorted(glob.glob(os.path.join(chunks_dir, "dev46_part_*")))
    if not chunks:
        raise RuntimeError(f"No dev46_part_* chunks in {chunks_dir}")

    try:
        subprocess.run(
            ["colab", "--auth=adc", "stop", "-s", session],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        allocated = None
        for gpu, to in (("T4", 60), ("L4", 50), ("T4", 90), ("A100", 50)):
            print(f"[COLAB] Requesting GPU={gpu} (timeout={to}s)...", flush=True)
            try:
                r = subprocess.run(
                    ["colab", "--auth=adc", "new", "-s", session, "--gpu", gpu],
                    timeout=to, stdin=subprocess.DEVNULL,
                )
                if r.returncode == 0:
                    allocated = gpu
                    break
            except subprocess.TimeoutExpired:
                subprocess.run(
                    ["colab", "--auth=adc", "stop", "-s", session],
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
        if not allocated:
            raise RuntimeError("No Colab GPU allocated")
        print(f"[COLAB READY] gpu={allocated} session={session}", flush=True)

        sh(["colab", "--auth=adc", "upload", "-s", session, cfg_path, "/content/train_cfg.json"], timeout=120)
        for fp in chunks:
            sh(["colab", "--auth=adc", "upload", "-s", session, fp, f"/content/{os.path.basename(fp)}"], timeout=240)
        sh(["colab", "--auth=adc", "exec", "-s", session, "--timeout", "1800", "-f", trainer_py], timeout=1860)
        for fn in ("model_bundle.json", "train_metrics.json"):
            sh(["colab", "--auth=adc", "download", "-s", session, f"/content/{fn}", os.path.join(out_dir, fn)], timeout=180)
    finally:
        subprocess.run(["colab", "--auth=adc", "stop", "-s", session], stdin=subprocess.DEVNULL)
        subprocess.run(["colab", "--auth=adc", "sessions"], stdin=subprocess.DEVNULL)


def main():
    ap = argparse.ArgumentParser(description="Monday Lite v3.5 46-Factor GCP+Colab End-to-End Orchestrator")
    ap.add_argument("--spec", required=True, help="Path to experiment TOML (e.g. experiments/exp006_crypto_v35_46f.toml)")
    ap.add_argument("--work-dir", required=True, help="Local output directory for artifacts/models/ledger")
    ap.add_argument("--bin-dir", required=True, help="Path containing Linux x86_64 monday_lab_extract_v35 & monday_lab_gate_v35")
    ap.add_argument("--project", default=DEFAULT_PROJECT)
    ap.add_argument("--zone", default=DEFAULT_ZONE)
    ap.add_argument("--machine", default=DEFAULT_MACHINE)
    ap.add_argument("--collector", default=DEFAULT_COLLECTOR)
    ap.add_argument("--skip-latest-hours", type=int, default=1)
    args = ap.parse_args()

    spec = tomllib.load(open(args.spec, "rb"))
    exp_dir = os.path.join(args.work_dir, spec["experiment_id"])
    chunks_dir = os.path.join(exp_dir, "chunks")
    os.makedirs(chunks_dir, exist_ok=True)
    gce_user = os.environ.get("USER", "proerror")
    trainer_py = os.path.join(os.path.dirname(os.path.abspath(__file__)), "train_colab_gpu.py")

    # Stage 1: Extract MTCN0046 Dev Tensor on ephemeral GCP 16-core VM
    vm1 = f"mlab-v35-s1-{int(time.time()) % 100000}"
    dev_days = spec["train_days"] + spec["val_days"]
    try:
        ip1 = create_gcp_vm(vm1, args.project, args.zone, args.machine)
        gssh(vm1, args.project, args.zone, "mkdir -p /tmp/mlab_bin /tmp/v35_raw /tmp/v35_out /tmp/v35_chunks")
        sh([
            "gcloud", "compute", "scp", f"--project={args.project}", f"--zone={args.zone}",
            os.path.join(args.bin_dir, "monday_lab_extract_v35"),
            f"{vm1}:/tmp/mlab_bin/",
        ], timeout=120)
        gssh(vm1, args.project, args.zone, "chmod +x /tmp/mlab_bin/monday_lab_extract_v35")
        stream_days_to_gcp(args.collector, ip1, dev_days, gce_user)
        gssh(
            vm1, args.project, args.zone,
            f"/tmp/mlab_bin/monday_lab_extract_v35 "
            f"--raw-dir /tmp/v35_raw "
            f"--symbols {','.join(spec['symbols'])} "
            f"--dates {','.join(dev_days)} "
            f"--val-dates {','.join(spec['val_days'])} "
            f"--skip-latest-hours {args.skip_latest_hours} "
            f"--ic-audit-out /tmp/v35_out/v35_46f_ic_audit.json "
            f"--export-mtcn46 /tmp/v35_out/dev_46f.bin.gz && "
            f"split -b 30m /tmp/v35_out/dev_46f.bin.gz /tmp/v35_chunks/dev46_part_",
            timeout=900,
        )
        r = subprocess.run(
            ["gcloud", "compute", "ssh", vm1, f"--project={args.project}", f"--zone={args.zone}",
             *SSH_FLAGS, "--command", "ls /tmp/v35_chunks/"],
            capture_output=True, text=True, check=True, timeout=60,
        )
        chunk_names = [x.strip() for x in r.stdout.splitlines() if x.strip()]
        dl_jobs = [("/tmp/v35_out/v35_46f_ic_audit.json", os.path.join(exp_dir, "v35_46f_ic_audit.json"))] + [
            (f"/tmp/v35_chunks/{cn}", os.path.join(chunks_dir, cn)) for cn in chunk_names
        ]
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
            futs = [
                ex.submit(
                    sh,
                    ["gcloud", "compute", "scp", f"--project={args.project}", f"--zone={args.zone}",
                     f"{vm1}:{rp}", lp],
                    True, 240,
                )
                for rp, lp in dl_jobs
            ]
            for f in futs:
                f.result()
    finally:
        delete_gcp_vm(vm1, args.project, args.zone)

    # Stage 2: Train 46F Ensemble on Colab GPU & immediately delete transient local chunks
    try:
        run_colab_v35(spec, chunks_dir, trainer_py, exp_dir)
    finally:
        shutil.rmtree(chunks_dir, ignore_errors=True)

    # Stage 3: Unseen Live Holdout 7-Gate Evaluation on ephemeral GCP 16-core VM
    vm3 = f"mlab-v35-s3-{int(time.time()) % 100000}"
    try:
        ip3 = create_gcp_vm(vm3, args.project, args.zone, args.machine)
        gssh(vm3, args.project, args.zone, "mkdir -p /tmp/mlab_bin /tmp/v35_raw /tmp/v35_out")
        sh([
            "gcloud", "compute", "scp", f"--project={args.project}", f"--zone={args.zone}",
            os.path.join(args.bin_dir, "monday_lab_gate_v35"),
            args.spec,
            os.path.join(exp_dir, "model_bundle.json"),
            f"{vm3}:/tmp/mlab_bin/",
        ], timeout=180)
        gssh(vm3, args.project, args.zone, "chmod +x /tmp/mlab_bin/monday_lab_gate_v35")
        stream_days_to_gcp(args.collector, ip3, spec["holdout_days"], gce_user)
        spec_bn = os.path.basename(args.spec)
        gssh(
            vm3, args.project, args.zone,
            f"/tmp/mlab_bin/monday_lab_gate_v35 "
            f"--spec /tmp/mlab_bin/{spec_bn} "
            f"--model-bundle /tmp/mlab_bin/model_bundle.json "
            f"--raw-dir /tmp/v35_raw "
            f"--holdout-dates {','.join(spec['holdout_days'])} "
            f"--skip-latest-hours {args.skip_latest_hours} "
            f"--ledger /tmp/v35_out/ledger.jsonl "
            f"--report-out /tmp/v35_out/gate_verdict.txt",
            timeout=900,
        )
        sh([
            "gcloud", "compute", "scp", f"--project={args.project}", f"--zone={args.zone}",
            f"{vm3}:/tmp/v35_out/*", exp_dir + "/",
        ], timeout=120)
    finally:
        delete_gcp_vm(vm3, args.project, args.zone)


if __name__ == "__main__":
    main()
