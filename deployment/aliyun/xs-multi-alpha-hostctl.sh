#!/usr/bin/env bash
# Fail-closed host controller for isolated Aliyun Tokyo xs_multi_alpha LiveSmall deployment.
#
# Invariants:
#   - `stage` NEVER enables or starts LiveSmall timers (Live remains disabled by default).
#   - `preflight` validates secret file permissions without sourcing shell code and runs
#     strictly read-only Bybit V5 sub-account checks (0 orders, 0 mutations).
#   - `activate` requires `--confirm-activate` and passing `preflight`.
#   - `pause` stops and disables both timers immediately.
#   - `readonly-export` never reads secrets.env or envelope.json.

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
UNITS=(
  "xs-multi-alpha-live-small-rebalance.service"
  "xs-multi-alpha-live-small-rebalance.timer"
  "xs-multi-alpha-live-small-monitor.service"
  "xs-multi-alpha-live-small-monitor.timer"
)
TIMERS=(
  "xs-multi-alpha-live-small-monitor.timer"
  "xs-multi-alpha-live-small-rebalance.timer"
)

TEST_ROOT=""
if [[ ${1:-} == "--test-root" ]]; then
  if [[ $EUID -eq 0 ]]; then
    echo "ERROR: --test-root is forbidden when running as root" >&2
    exit 2
  fi
  TEST_ROOT=${2:-}
  shift 2
  if [[ -z $TEST_ROOT || $TEST_ROOT == "/" || $TEST_ROOT == *".."* ]]; then
    echo "ERROR: invalid --test-root path: $TEST_ROOT" >&2
    exit 2
  fi
fi

if [[ -n $TEST_ROOT ]]; then
  APP_DIR="${TEST_ROOT}/opt/monday-xs-multi-alpha"
  STATE_ROOT="${TEST_ROOT}/var/lib/monday-xs-live-small"
  STATE_DIR="${STATE_ROOT}/main_b_allweather_4f"
  ETC_DIR="${TEST_ROOT}/etc/monday-xs-live-small"
  SYSTEMD_DIR="${TEST_ROOT}/etc/systemd/system"
else
  APP_DIR="/opt/monday-xs-multi-alpha"
  STATE_ROOT="/var/lib/monday-xs-live-small"
  STATE_DIR="${STATE_ROOT}/main_b_allweather_4f"
  ETC_DIR="/etc/monday-xs-live-small"
  SYSTEMD_DIR="/etc/systemd/system"
fi

SECRETS_FILE="${ETC_DIR}/secrets.env"
ENVELOPE_FILE="${ETC_DIR}/envelope.json"

sha256_file() {
  local target=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$target" | awk '{print $1}'
  else
    shasum -a 256 "$target" | awk '{print $1}'
  fi
}

require_root_in_prod() {
  if [[ -z $TEST_ROOT && $EUID -ne 0 ]]; then
    echo "ERROR: this command requires root (use sudo)" >&2
    exit 2
  fi
}

cmd_stage() {
  require_root_in_prod
  local tarball=${1:-}
  local expected_sha=${2:-}
  local git_commit=${3:-}

  if [[ -z $tarball || -z $expected_sha || -z $git_commit ]]; then
    echo "Usage: $0 stage <release-tarball> <expected-sha256> <git-commit-40hex>" >&2
    exit 2
  fi
  if [[ ! $expected_sha =~ ^[a-f0-9]{64}$ ]]; then
    echo "ERROR: expected-sha256 must be 64 lowercase hex characters" >&2
    exit 2
  fi
  if [[ ! $git_commit =~ ^[a-f0-9]{40}$ ]]; then
    echo "ERROR: git-commit must be 40 lowercase hex characters" >&2
    exit 2
  fi
  if [[ -L $tarball || ! -f $tarball ]]; then
    echo "ERROR: tarball must be a regular non-symlink file: $tarball" >&2
    exit 2
  fi

  local actual_sha
  actual_sha=$(sha256_file "$tarball")
  if [[ $actual_sha != "$expected_sha" ]]; then
    echo "ERROR: tarball SHA-256 mismatch: got $actual_sha, expected $expected_sha" >&2
    exit 2
  fi

  TMP_STAGE=$(mktemp -d)
  trap '[[ -n ${TMP_STAGE:-} ]] && rm -rf "$TMP_STAGE"' EXIT
  tar -xzf "$tarball" -C "$TMP_STAGE"
  if [[ ! -f "$TMP_STAGE/python/xs_multi_alpha/runner.py" || ! -f "$TMP_STAGE/python/xs_multi_alpha/envelope.py" ]]; then
    echo "ERROR: archive missing required python/xs_multi_alpha runtime files" >&2
    exit 2
  fi

  # Verify full unit test suite inside extracted archive BEFORE promoting into APP_DIR.
  (cd "$TMP_STAGE" && PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s python/xs_multi_alpha/tests >&2)

  local spec_sha
  spec_sha=$(cd "$TMP_STAGE" && PYTHONDONTWRITEBYTECODE=1 python3 -m python.xs_multi_alpha.runner verify-spec --profile main_b_allweather_4f | python3 -c 'import json,sys; print(json.load(sys.stdin)["spec_sha256"])')

  mkdir -p "$APP_DIR" "$STATE_DIR" "$ETC_DIR" "$SYSTEMD_DIR"
  rm -rf "${APP_DIR}/python"
  cp -R "$TMP_STAGE/python" "${APP_DIR}/python"

  local staged_at
  staged_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  cat > "${APP_DIR}/RELEASE_INFO.json" <<EOF
{
  "code_archive_sha256": "${actual_sha}",
  "git_commit": "${git_commit}",
  "mode": "live_small",
  "profile": "main_b_allweather_4f",
  "repo": "proerror77/monday",
  "spec_sha256": "${spec_sha}",
  "staged_at_utc": "${staged_at}"
}
EOF

  for u in "${UNITS[@]}"; do
    install -m 0644 "${SCRIPT_DIR}/${u}" "${SYSTEMD_DIR}/${u}"
  done

  if [[ -z $TEST_ROOT ]]; then
    if ! id -u mondayxs >/dev/null 2>&1; then
      useradd --system --no-create-home --shell /usr/sbin/nologin mondayxs
    fi
    chown -R mondayxs:mondayxs "$APP_DIR" "$STATE_ROOT"
    chmod 0750 "$STATE_ROOT" "$STATE_DIR"
    chown root:mondayxs "$ETC_DIR"
    chmod 0750 "$ETC_DIR"
    systemctl daemon-reload

    # Invariant: staging MUST leave LiveSmall timers disabled and stopped.
    for t in "${TIMERS[@]}"; do
      if systemctl is-active --quiet "$t" || systemctl is-enabled --quiet "$t" 2>/dev/null; then
        echo "ERROR: timer $t is active or enabled during stage; pause before re-staging" >&2
        exit 2
      fi
    done
  fi

  cat <<EOF
{
  "event": "xs_multi_alpha_staged",
  "app_dir": "${APP_DIR}",
  "state_dir": "${STATE_DIR}",
  "git_commit": "${git_commit}",
  "code_archive_sha256": "${actual_sha}",
  "spec_sha256": "${spec_sha}",
  "live_timers_enabled": false,
  "staged_at_utc": "${staged_at}"
}
EOF
}

cmd_preflight() {
  local allow_existing_flag=""
  while (($#)); do
    case "$1" in
      --allow-existing-positions) allow_existing_flag="--allow-existing-positions"; shift ;;
      *) echo "ERROR: unknown preflight option: $1" >&2; exit 2 ;;
    esac
  done

  if [[ ! -f "${APP_DIR}/python/xs_multi_alpha/envelope.py" ]]; then
    echo "ERROR: xs_multi_alpha not staged at ${APP_DIR}; run stage first" >&2
    exit 2
  fi

  # Validate file ownership/permissions AND parse secrets.env strictly in Python (never shell-source).
  PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="${APP_DIR}" python3 - \
    "$ETC_DIR" "$SECRETS_FILE" "$ENVELOPE_FILE" "$STATE_DIR" "${TEST_ROOT:-}" "$allow_existing_flag" <<'PY'
import json
import os
import stat
import subprocess
import sys

etc_dir, secrets_file, envelope_file, state_dir, test_root, allow_existing = sys.argv[1:7]
in_prod = (test_root == "")

def fail(msg: str) -> None:
    print(json.dumps({"event": "preflight_rejected", "error": msg}, indent=2), file=sys.stderr)
    raise SystemExit(2)

for label, path, allowed_modes in (
    ("etc_dir", etc_dir, None),
    ("secrets.env", secrets_file, (0o400,)),
    ("envelope.json", envelope_file, (0o400, 0o440, 0o600, 0o640)),
):
    if os.path.islink(path):
        fail(f"{label} must not be a symlink: {path}")
    if not os.path.exists(path):
        fail(f"missing required {label}: {path}")
    st = os.stat(path)
    mode = st.st_mode & 0o777
    if label == "etc_dir":
        if not stat.S_ISDIR(st.st_mode):
            fail(f"{label} must be a directory: {path}")
        if (mode & 0o027) != 0:
            fail(f"{label} permissions too open ({oct(mode)}); require no group-write or world access")
    else:
        if not stat.S_ISREG(st.st_mode):
            fail(f"{label} must be a regular file: {path}")
        if mode not in allowed_modes:
            fail(f"{label} permissions {oct(mode)} not in allowed {[oct(m) for m in allowed_modes]}")
    if in_prod and st.st_uid != 0:
        fail(f"{label} must be owned by root (uid=0), got uid={st.st_uid}")

allowed_keys = {"BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY"}
parsed = {}
with open(secrets_file, "r", encoding="utf-8") as f:
    for line_no, raw in enumerate(f, start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            fail(f"malformed line {line_no} in secrets.env")
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip()
        if k not in allowed_keys:
            fail(f"unexpected key '{k}' on line {line_no} of secrets.env")
        if k in parsed:
            fail(f"duplicate key '{k}' on line {line_no} of secrets.env")
        if not v or any(ch.isspace() for ch in v) or any(ch in v for ch in ("'", '"', ";", "$", "`", "\\")):
            fail(f"invalid or quoted/unsafe value for {k} on line {line_no} of secrets.env")
        parsed[k] = v

missing = sorted(allowed_keys - set(parsed.keys()))
if missing:
    fail(f"secrets.env missing required keys: {missing}")

env = {
    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    "PYTHONDONTWRITEBYTECODE": "1",
    "PYTHONPATH": os.environ["PYTHONPATH"],
    **parsed,
}
cmd = [
    sys.executable,
    "-m",
    "python.xs_multi_alpha.envelope",
    "preflight-account",
    "--envelope",
    envelope_file,
    "--state-dir",
    state_dir,
]
if allow_existing:
    cmd.append(allow_existing)

proc = subprocess.run(cmd, env=env, capture_output=True, text=True)
if proc.stdout:
    sys.stdout.write(proc.stdout)
if proc.stderr:
    sys.stderr.write(proc.stderr)
raise SystemExit(proc.returncode)
PY
}

cmd_activate() {
  require_root_in_prod
  local confirmed=false
  local preflight_args=()
  while (($#)); do
    case "$1" in
      --confirm-activate) confirmed=true; shift ;;
      --allow-existing-positions) preflight_args+=("--allow-existing-positions"); shift ;;
      *) echo "ERROR: unknown activate option: $1" >&2; exit 2 ;;
    esac
  done
  if [[ $confirmed != true ]]; then
    echo "ERROR: activate requires explicit --confirm-activate flag" >&2
    exit 2
  fi

  if [[ ! -f "${APP_DIR}/RELEASE_INFO.json" ]]; then
    echo "ERROR: missing ${APP_DIR}/RELEASE_INFO.json; run stage before activate" >&2
    exit 2
  fi

  # Mandatory fail-closed read-only preflight before enabling ANY LiveSmall timer.
  cmd_preflight "${preflight_args[@]}"

  if [[ -z $TEST_ROOT ]]; then
    systemctl daemon-reload
    systemctl enable --now "${TIMERS[@]}"
    local mon_active reb_active
    mon_active=$(systemctl is-active xs-multi-alpha-live-small-monitor.timer)
    reb_active=$(systemctl is-active xs-multi-alpha-live-small-rebalance.timer)
    cat <<EOF
{
  "event": "xs_multi_alpha_live_small_activated",
  "monitor_timer": "${mon_active}",
  "rebalance_timer": "${reb_active}",
  "activated_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
  fi
}

cmd_pause() {
  require_root_in_prod
  if [[ -z $TEST_ROOT ]]; then
    systemctl disable --now "${TIMERS[@]}" 2>/dev/null || true
    local mon_state reb_state
    mon_state=$(systemctl is-active xs-multi-alpha-live-small-monitor.timer 2>/dev/null || true)
    reb_state=$(systemctl is-active xs-multi-alpha-live-small-rebalance.timer 2>/dev/null || true)
    cat <<EOF
{
  "event": "xs_multi_alpha_live_small_paused",
  "monitor_timer": "${mon_state:-inactive}",
  "rebalance_timer": "${reb_state:-inactive}",
  "paused_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
  fi
}

cmd_readonly_export() {
  # Strictly read-only JSON export for GCP MondayV3 forced-command SSH sync.
  # Never accesses ETC_DIR, secrets.env, or envelope.json.
  PYTHONDONTWRITEBYTECODE=1 python3 - "$APP_DIR" "$STATE_DIR" <<'PY'
import datetime
import hashlib
import json
import os
import socket
import sys

app_dir, state_dir = sys.argv[1:3]
rel_path = os.path.join(app_dir, "RELEASE_INFO.json")
state_path = os.path.join(state_dir, "state.json")
ledger_path = os.path.join(state_dir, "ledger.jsonl")

def read_opt(path: str):
    if not os.path.exists(path):
        return None, None
    with open(path, "rb") as f:
        raw = f.read()
    return raw.decode("utf-8"), hashlib.sha256(raw).hexdigest()

rel_raw, rel_sha = read_opt(rel_path)
st_raw, st_sha = read_opt(state_path)
led_raw, led_sha = read_opt(ledger_path)

ledger_events = []
if led_raw:
    lines = [ln.strip() for ln in led_raw.splitlines() if ln.strip()]
    # Bound payload size to latest 250 append-only ledger records
    for ln in lines[-250:]:
        ledger_events.append(json.loads(ln))

out = {
    "host": socket.gethostname(),
    "exportedAtUtc": datetime.datetime.now(tz=datetime.timezone.utc).isoformat(),
    "releaseSha256": rel_sha,
    "releaseInfo": json.loads(rel_raw) if rel_raw else None,
    "stateSha256": st_sha,
    "state": json.loads(st_raw) if st_raw else None,
    "ledgerSha256": led_sha,
    "ledgerEvents": ledger_events,
}
print(json.dumps(out, sort_keys=True))
PY
}

SUBCMD=${1:-}
if [[ -z $SUBCMD ]]; then
  echo "Usage: $0 [--test-root <dir>] <stage|preflight|activate|pause|readonly-export> [args...]" >&2
  exit 2
fi
shift

case "$SUBCMD" in
  stage) cmd_stage "$@" ;;
  preflight) cmd_preflight "$@" ;;
  activate) cmd_activate "$@" ;;
  pause) cmd_pause "$@" ;;
  readonly-export) cmd_readonly_export "$@" ;;
  *)
    echo "ERROR: unknown subcommand: $SUBCMD" >&2
    exit 2
    ;;
esac
