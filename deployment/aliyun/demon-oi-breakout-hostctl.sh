#!/usr/bin/env bash
# Fail-closed host controller for isolated Aliyun Tokyo Engine 3A demon_oi_breakout LiveSmall deployment.
#
# Invariants:
#   - `stage` accepts `--profile <demon_oi_breakout_v1|demon_oi_breakout_micro_100>` (default `demon_oi_breakout_v1`),
#     checks all timers AND services are stopped/disabled BEFORE any filesystem mutation, verifies tarball
#     SHA-256 via O_NOFOLLOW single-copy extraction, runs the archive unit tests and `verify-spec`, renders
#     systemd units for that profile, and NEVER enables or starts LiveSmall timers.
#   - `preflight` resolves staged profile from RELEASE_INFO.json, verifies installed systemd service units
#     match that profile, enforces strict ownership/permissions (root:root 0400 secrets.env, root:mondaydemon
#     0440/0640 envelope.json, 0750 etc_dir), parses secrets.env in Python without shell eval, drops privileges
#     to mondaydemon in prod, and runs strictly read-only Bybit V5 sub-account checks (0 orders, 0 mutations).
#   - `activate` requires `--confirm-activate` and passing `preflight`.
#   - `pause` stops and disables both timers AND stops both services, verifying all four are stopped/disabled.
#   - `readonly-export` never reads secrets.env or envelope.json.

set -euo pipefail

SCRIPT_PATH="${BASH_SOURCE[0]}"
while [[ -L $SCRIPT_PATH ]]; do
  LINK_DIR=$(cd -P "$(dirname "$SCRIPT_PATH")" && pwd)
  SCRIPT_PATH=$(readlink "$SCRIPT_PATH")
  [[ $SCRIPT_PATH != /* ]] && SCRIPT_PATH="${LINK_DIR}/${SCRIPT_PATH}"
done
SCRIPT_DIR=$(cd -P "$(dirname "$SCRIPT_PATH")" && pwd)

SERVICE_PROFILE="demon_oi_breakout_v1"
SERVICE_USER="mondaydemon"
SERVICES=(
  "demon-oi-breakout-live-small-scan.service"
  "demon-oi-breakout-live-small-monitor.service"
)
TIMERS=(
  "demon-oi-breakout-live-small-monitor.timer"
  "demon-oi-breakout-live-small-scan.timer"
)

TEST_ROOT=""
SYSTEMCTL_BIN="systemctl"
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
  if [[ -n ${DEMON_TEST_SYSTEMCTL:-} ]]; then
    SYSTEMCTL_BIN=$DEMON_TEST_SYSTEMCTL
  fi
fi

if [[ -n $TEST_ROOT ]]; then
  APP_DIR="${TEST_ROOT}/opt/monday-demon-oi-breakout"
  STATE_ROOT="${TEST_ROOT}/var/lib/monday-demon-oi-breakout-live-small"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"
  ETC_DIR="${TEST_ROOT}/etc/monday-demon-oi-breakout-live-small"
  SYSTEMD_DIR="${TEST_ROOT}/etc/systemd/system"
else
  APP_DIR="/opt/monday-demon-oi-breakout"
  STATE_ROOT="/var/lib/monday-demon-oi-breakout-live-small"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"
  ETC_DIR="/etc/monday-demon-oi-breakout-live-small"
  SYSTEMD_DIR="/etc/systemd/system"
fi

SECRETS_FILE="${ETC_DIR}/secrets.env"
ENVELOPE_FILE="${ETC_DIR}/envelope.json"
TMP_STAGE=""

require_root_in_prod() {
  if [[ -z $TEST_ROOT && $EUID -ne 0 ]]; then
    echo "ERROR: this command requires root (use sudo)" >&2
    exit 2
  fi
}

should_use_systemctl() {
  [[ -z $TEST_ROOT || -n ${DEMON_TEST_SYSTEMCTL:-} ]]
}

query_unit_active_state() {
  local unit=$1
  local err_file out rc err
  err_file=$(mktemp)
  rc=0
  out=$("$SYSTEMCTL_BIN" is-active "$unit" 2>"$err_file") || rc=$?
  err=$(cat "$err_file" 2>/dev/null || true)
  rm -f "$err_file"
  out=$(printf '%s' "$out" | tr -d '\r' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
  case "$out" in
    inactive|failed)
      if [[ $rc -ne 3 && $rc -ne 4 ]]; then
        echo "ERROR: unexpected systemctl is-active exit code for $unit (state=${out}, rc=${rc}, stderr=${err})" >&2
        return 2
      fi
      printf '%s\n' "$out"
      return 0
      ;;
    active|activating|deactivating|reloading|refreshing|maintenance)
      echo "ERROR: unit $unit is not stopped (state=${out}); run pause and verify stopped before proceeding" >&2
      return 2
      ;;
    *)
      echo "ERROR: failed to verify systemd active state for $unit (rc=${rc}, stdout='${out}', stderr='${err}')" >&2
      return 2
      ;;
  esac
}

query_unit_enabled_state() {
  local unit=$1
  local err_file out rc err
  err_file=$(mktemp)
  rc=0
  out=$("$SYSTEMCTL_BIN" is-enabled "$unit" 2>"$err_file") || rc=$?
  err=$(cat "$err_file" 2>/dev/null || true)
  rm -f "$err_file"
  out=$(printf '%s' "$out" | tr -d '\r' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
  case "$out" in
    disabled|masked|masked-runtime|not-found)
      if [[ $rc -ne 1 && $rc -ne 4 ]]; then
        echo "ERROR: unexpected systemctl is-enabled exit code for $unit (state=${out}, rc=${rc}, stderr=${err})" >&2
        return 2
      fi
      printf '%s\n' "$out"
      return 0
      ;;
    enabled|enabled-runtime|linked|linked-runtime|alias|indirect|generated|transient)
      echo "ERROR: timer $unit is enabled (state=${out}); run pause and verify disabled before proceeding" >&2
      return 2
      ;;
    "")
      if [[ ! -e "${SYSTEMD_DIR}/${unit}" && ( $rc -eq 1 || $rc -eq 4 ) && $err == *"Failed to get unit file state for ${unit}: No such file or directory"* ]]; then
        printf '%s\n' "not-found"
        return 0
      fi
      echo "ERROR: failed to verify systemd enabled state for $unit (rc=${rc}, stderr='${err}')" >&2
      return 2
      ;;
    *)
      echo "ERROR: failed to verify systemd enabled state for $unit (rc=${rc}, stdout='${out}', stderr='${err}')" >&2
      return 2
      ;;
  esac
}

assert_all_units_stopped_and_disabled() {
  if ! should_use_systemctl; then
    return 0
  fi
  local u
  for u in "${TIMERS[@]}"; do
    query_unit_active_state "$u" >/dev/null
    query_unit_enabled_state "$u" >/dev/null
  done
  for u in "${SERVICES[@]}"; do
    query_unit_active_state "$u" >/dev/null
  done
}

validate_profile_name() {
  local prof=${1:-}
  case "$prof" in
    demon_oi_breakout_v1|demon_oi_breakout_micro_100) return 0 ;;
    *)
      echo "ERROR: unsupported LiveSmall profile '$prof' (allowed: demon_oi_breakout_v1, demon_oi_breakout_micro_100)" >&2
      exit 2
      ;;
  esac
}

resolve_staged_profile() {
  local rel="${APP_DIR}/RELEASE_INFO.json"
  if [[ -L $rel || ! -f $rel ]]; then
    echo "ERROR: missing ${rel}; run stage first" >&2
    exit 2
  fi
  local staged_prof
  staged_prof=$(PYTHONDONTWRITEBYTECODE=1 python3 - "$rel" <<'PY'
import json, os, sys
try:
    fd = os.open(sys.argv[1], os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "r", encoding="utf-8") as f:
        d = json.load(f)
    p = str(d.get("profile") or "").strip()
    if p not in ("demon_oi_breakout_v1", "demon_oi_breakout_micro_100"):
        raise ValueError(f"unsupported profile: {p!r}")
    print(p)
except Exception as exc:
    print(f"ERROR: invalid RELEASE_INFO.json: {exc}", file=sys.stderr)
    raise SystemExit(2)
PY
)
  validate_profile_name "$staged_prof"
  SERVICE_PROFILE="$staged_prof"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"
}

verify_installed_service_units_match_profile() {
  local prof=$1
  local u unit_path
  for u in "${SERVICES[@]}"; do
    unit_path="${SYSTEMD_DIR}/${u}"
    if [[ -L $unit_path || ! -f $unit_path ]]; then
      echo "ERROR: missing installed systemd unit ${unit_path}; run stage first" >&2
      exit 2
    fi
    if ! grep -Eq "^ExecStart=.*--profile ${prof} --state-dir /var/lib/monday-demon-oi-breakout-live-small/${prof}( |$)" "$unit_path"; then
      echo "ERROR: installed unit ${unit_path} does not match staged profile ${prof}" >&2
      exit 2
    fi
  done
}

cmd_stage() {
  require_root_in_prod
  while (($#)); do
    case "$1" in
      --profile)
        SERVICE_PROFILE=${2:-}
        shift 2 || { echo "ERROR: --profile requires a value" >&2; exit 2; }
        ;;
      --*)
        echo "ERROR: unknown stage option: $1" >&2
        exit 2
        ;;
      *) break ;;
    esac
  done
  validate_profile_name "$SERVICE_PROFILE"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"

  local tarball=${1:-}
  local expected_sha=${2:-}
  local git_commit=${3:-}
  if [[ -z $tarball || -z $expected_sha || -z $git_commit ]]; then
    echo "Usage: $0 stage [--profile demon_oi_breakout_v1|demon_oi_breakout_micro_100] <release-tarball> <expected-sha256> <git-commit-40hex>" >&2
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

  assert_all_units_stopped_and_disabled

  TMP_STAGE=$(mktemp -d)
  chmod 0700 "$TMP_STAGE"
  trap '[[ -n ${TMP_STAGE:-} ]] && rm -rf "$TMP_STAGE"' EXIT

  local actual_sha
  actual_sha=$(PYTHONDONTWRITEBYTECODE=1 python3 - "$tarball" "$expected_sha" "$TMP_STAGE" <<'PY'
import hashlib, os, stat, sys, tarfile

src_path, expected_sha, tmp_stage = sys.argv[1:4]
O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
copy_path = os.path.join(tmp_stage, "verified-release.tar.gz")

src_fd = os.open(src_path, os.O_RDONLY | O_NOFOLLOW)
try:
    st = os.fstat(src_fd)
    if not stat.S_ISREG(st.st_mode):
        print(f"ERROR: tarball is not a regular file: {src_path}", file=sys.stderr)
        raise SystemExit(2)
    h = hashlib.sha256()
    dst_fd = os.open(copy_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | O_NOFOLLOW, 0o600)
    try:
        with os.fdopen(src_fd, "rb") as src_fp, os.fdopen(dst_fd, "wb") as dst_fp:
            src_fd = -1
            dst_fd = -1
            while True:
                buf = src_fp.read(65536)
                if not buf:
                    break
                h.update(buf)
                dst_fp.write(buf)
            dst_fp.flush()
    finally:
        if dst_fd >= 0:
            os.close(dst_fd)
finally:
    if src_fd >= 0:
        os.close(src_fd)

digest = h.hexdigest()
if digest != expected_sha:
    print(f"ERROR: tarball SHA-256 mismatch: got {digest}, expected {expected_sha}", file=sys.stderr)
    raise SystemExit(2)

stage_real = os.path.realpath(tmp_stage)
with tarfile.open(copy_path, "r:gz") as tf:
    members = tf.getmembers()
    for m in members:
        if m.issym() or m.islnk() or m.isdev() or m.isfifo():
            print(f"ERROR: refusing unsafe tar member type: {m.name}", file=sys.stderr)
            raise SystemExit(2)
        if m.name.startswith("/") or ".." in m.name.split("/"):
            print(f"ERROR: refusing unsafe tar member path: {m.name}", file=sys.stderr)
            raise SystemExit(2)
        dest = os.path.realpath(os.path.join(stage_real, m.name))
        if dest != stage_real and not dest.startswith(stage_real + os.sep):
            print(f"ERROR: tar member escapes staging dir: {m.name}", file=sys.stderr)
            raise SystemExit(2)
    for m in members:
        tf.extract(m, path=stage_real)

os.unlink(copy_path)
print(digest)
PY
)

  if [[ ! -f "$TMP_STAGE/python/demon_oi_breakout/runner.py" || ! -f "$TMP_STAGE/python/demon_oi_breakout/envelope.py" ]]; then
    echo "ERROR: archive missing required python/demon_oi_breakout runtime files" >&2
    exit 2
  fi

  # Verify full unit test suite + verify-spec inside extracted archive BEFORE promoting into APP_DIR.
  (cd "$TMP_STAGE" && PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s python/demon_oi_breakout/tests >&2)

  local spec_sha
  spec_sha=$(cd "$TMP_STAGE" && PYTHONDONTWRITEBYTECODE=1 python3 -m python.demon_oi_breakout.runner verify-spec --profile "$SERVICE_PROFILE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["spec_sha256"])')
  if [[ ! $spec_sha =~ ^[a-f0-9]{64}$ ]]; then
    echo "ERROR: invalid spec_sha256 from verify-spec: $spec_sha" >&2
    exit 2
  fi

  assert_all_units_stopped_and_disabled

  if [[ -z $TEST_ROOT ]]; then
    if ! id -u "$SERVICE_USER" >/dev/null 2>&1; then
      useradd --system --no-create-home --shell /usr/sbin/nologin "$SERVICE_USER"
    fi
  fi

  mkdir -p "$APP_DIR" "$STATE_DIR" "$ETC_DIR" "$SYSTEMD_DIR"
  for chk in "${APP_DIR}/python" "${APP_DIR}/RELEASE_INFO.json"; do
    if [[ -L $chk ]]; then
      echo "ERROR: refusing symlinked path: $chk" >&2
      exit 2
    fi
  done
  rm -rf "${APP_DIR:?}/python"
  cp -R "$TMP_STAGE/python" "${APP_DIR}/python"

  local staged_at
  staged_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  cat > "${APP_DIR}/RELEASE_INFO.json" <<EOF
{
  "code_archive_sha256": "${actual_sha}",
  "git_commit": "${git_commit}",
  "mode": "live_small",
  "profile": "${SERVICE_PROFILE}",
  "repo": "proerror77/monday",
  "spec_sha256": "${spec_sha}",
  "staged_at_utc": "${staged_at}"
}
EOF

  for u in "${TIMERS[@]}"; do
    install -m 0644 "${SCRIPT_DIR}/${u}" "${SYSTEMD_DIR}/${u}"
  done
  for u in "${SERVICES[@]}"; do
    sed "s/demon_oi_breakout_v1/${SERVICE_PROFILE}/g" "${SCRIPT_DIR}/${u}" > "${TMP_STAGE}/${u}"
    install -m 0644 "${TMP_STAGE}/${u}" "${SYSTEMD_DIR}/${u}"
  done

  if [[ -z $TEST_ROOT ]]; then
    chown -R "root:${SERVICE_USER}" "$APP_DIR"
    find "$APP_DIR" -type d -exec chmod 0750 {} +
    find "$APP_DIR" -type f -exec chmod 0640 {} +
    chown "root:${SERVICE_USER}" "$STATE_ROOT" "$ETC_DIR"
    chmod 0750 "$STATE_ROOT" "$ETC_DIR"
    chown -R "${SERVICE_USER}:${SERVICE_USER}" "$STATE_DIR"
    chmod 0750 "$STATE_DIR"
  fi
  if should_use_systemctl; then
    "$SYSTEMCTL_BIN" daemon-reload
    assert_all_units_stopped_and_disabled
  fi

  cat <<EOF
{
  "event": "demon_oi_breakout_staged",
  "app_dir": "${APP_DIR}",
  "state_dir": "${STATE_DIR}",
  "profile": "${SERVICE_PROFILE}",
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

  if [[ ! -f "${APP_DIR}/python/demon_oi_breakout/envelope.py" ]]; then
    echo "ERROR: demon_oi_breakout not staged at ${APP_DIR}; run stage first" >&2
    exit 2
  fi
  resolve_staged_profile
  verify_installed_service_units_match_profile "$SERVICE_PROFILE"

  PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="${APP_DIR}" python3 - \
    "$ETC_DIR" "$SECRETS_FILE" "$ENVELOPE_FILE" "$STATE_DIR" "${TEST_ROOT:-}" "$SERVICE_PROFILE" "$SERVICE_USER" "$allow_existing_flag" <<'PY'
import grp
import json
import os
import pwd
import stat
import subprocess
import sys

etc_dir, secrets_file, envelope_file, state_dir, test_root, svc_profile, svc_user, allow_existing = sys.argv[1:9]
in_prod = (test_root == "")

def fail(msg: str) -> None:
    print(json.dumps({"event": "preflight_rejected", "error": msg}, indent=2), file=sys.stderr)
    raise SystemExit(2)

svc_pw = None
svc_gid = None
if in_prod:
    try:
        svc_pw = pwd.getpwnam(svc_user)
        svc_gid = grp.getgrnam(svc_user).gr_gid
    except KeyError:
        fail(f"required service user/group '{svc_user}' does not exist; run stage first")
    if svc_pw.pw_gid != svc_gid:
        fail(f"service user '{svc_user}' primary gid mismatch ({svc_pw.pw_gid} != {svc_gid})")

for label, path in (
    ("etc_dir", etc_dir),
    ("secrets.env", secrets_file),
    ("envelope.json", envelope_file),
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
        if (mode & 0o027) != 0 or (mode & 0o050) != 0o050:
            fail(f"{label} permissions {oct(mode)} invalid; require 0750")
        if in_prod and (st.st_uid != 0 or st.st_gid != svc_gid):
            fail(f"{label} must be owned by root:{svc_user}, got uid={st.st_uid} gid={st.st_gid}")
    elif label == "secrets.env":
        if not stat.S_ISREG(st.st_mode):
            fail(f"{label} must be a regular file: {path}")
        if mode != 0o400:
            fail(f"{label} permissions {oct(mode)} invalid; require strictly 0400")
        if in_prod and (st.st_uid != 0 or st.st_gid != 0):
            fail(f"{label} must be owned by root:root, got uid={st.st_uid} gid={st.st_gid}")
    else:
        if not stat.S_ISREG(st.st_mode):
            fail(f"{label} must be a regular file: {path}")
        if mode not in (0o440, 0o640):
            fail(f"{label} permissions {oct(mode)} invalid; require 0440 or 0640")
        if in_prod and (st.st_uid != 0 or st.st_gid != svc_gid):
            fail(f"{label} must be owned by root:{svc_user}, got uid={st.st_uid} gid={st.st_gid}")

allowed_keys = {"BYBIT_API_KEY", "BYBIT_API_SECRET", "MONDAY_ENVELOPE_HMAC_KEY"}
parsed = {}
sec_fd = os.open(secrets_file, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
with os.fdopen(sec_fd, "r", encoding="utf-8") as f:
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
    "python.demon_oi_breakout.envelope",
    "preflight-account",
    "--envelope",
    envelope_file,
    "--state-dir",
    state_dir,
    "--expected-profile",
    svc_profile,
]
if allow_existing:
    cmd.append(allow_existing)

run_kwargs = {"env": env, "capture_output": True, "text": True}
if in_prod and svc_pw is not None:
    run_kwargs["user"] = svc_pw.pw_uid
    run_kwargs["group"] = svc_pw.pw_gid
    run_kwargs["extra_groups"] = []

proc = subprocess.run(cmd, **run_kwargs)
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

  cmd_preflight "${preflight_args[@]}"

  if should_use_systemctl; then
    "$SYSTEMCTL_BIN" daemon-reload
    "$SYSTEMCTL_BIN" enable --now "${TIMERS[@]}"
    local mon_active scan_active
    mon_active=$("$SYSTEMCTL_BIN" is-active demon-oi-breakout-live-small-monitor.timer)
    scan_active=$("$SYSTEMCTL_BIN" is-active demon-oi-breakout-live-small-scan.timer)
    if [[ $mon_active != "active" || $scan_active != "active" ]]; then
      echo "ERROR: expected both timers active after enable (monitor=${mon_active}, scan=${scan_active})" >&2
      exit 2
    fi
    cat <<EOF
{
  "event": "demon_oi_breakout_live_small_activated",
  "monitor_timer": "${mon_active}",
  "scan_timer": "${scan_active}",
  "activated_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
  fi
}

cmd_pause() {
  require_root_in_prod
  if should_use_systemctl; then
    local existing_timers=() missing_timers=()
    local existing_services=() missing_services=()
    local u
    for u in "${TIMERS[@]}"; do
      if [[ -e "${SYSTEMD_DIR}/${u}" ]]; then
        existing_timers+=("$u")
      else
        missing_timers+=("$u")
      fi
    done
    for u in "${SERVICES[@]}"; do
      if [[ -e "${SYSTEMD_DIR}/${u}" ]]; then
        existing_services+=("$u")
      else
        missing_services+=("$u")
      fi
    done

    if ((${#existing_timers[@]} > 0)); then
      "$SYSTEMCTL_BIN" disable --now "${existing_timers[@]}"
    fi
    if ((${#missing_timers[@]} > 0)); then
      "$SYSTEMCTL_BIN" disable --now "${missing_timers[@]}" >/dev/null 2>&1 || true
    fi
    if ((${#existing_services[@]} > 0)); then
      "$SYSTEMCTL_BIN" stop "${existing_services[@]}"
    fi
    if ((${#missing_services[@]} > 0)); then
      "$SYSTEMCTL_BIN" stop "${missing_services[@]}" >/dev/null 2>&1 || true
    fi

    local mon_t scan_t mon_s scan_s mon_t_en scan_t_en
    mon_t=$(query_unit_active_state demon-oi-breakout-live-small-monitor.timer)
    mon_t_en=$(query_unit_enabled_state demon-oi-breakout-live-small-monitor.timer)
    scan_t=$(query_unit_active_state demon-oi-breakout-live-small-scan.timer)
    scan_t_en=$(query_unit_enabled_state demon-oi-breakout-live-small-scan.timer)
    mon_s=$(query_unit_active_state demon-oi-breakout-live-small-monitor.service)
    scan_s=$(query_unit_active_state demon-oi-breakout-live-small-scan.service)
    cat <<EOF
{
  "event": "demon_oi_breakout_live_small_paused",
  "monitor_timer": "${mon_t}",
  "monitor_timer_enabled": "${mon_t_en}",
  "scan_timer": "${scan_t}",
  "scan_timer_enabled": "${scan_t_en}",
  "monitor_service": "${mon_s}",
  "scan_service": "${scan_s}",
  "paused_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
  fi
}

cmd_readonly_export() {
  PYTHONDONTWRITEBYTECODE=1 python3 - "$APP_DIR" "$STATE_ROOT" "$SERVICE_PROFILE" <<'PY'
import datetime
import hashlib
import json
import os
import socket
import sys

app_dir, state_root, default_profile = sys.argv[1:4]
rel_path = os.path.join(app_dir, "RELEASE_INFO.json")

def read_opt(path: str):
    if not os.path.exists(path):
        return None, None
    with open(path, "rb") as f:
        raw = f.read()
    return raw.decode("utf-8"), hashlib.sha256(raw).hexdigest()

rel_raw, rel_sha = read_opt(rel_path)
rel_info = json.loads(rel_raw) if rel_raw else None
active_profile = (
    str(rel_info["profile"])
    if isinstance(rel_info, dict)
    and rel_info.get("profile") in ("demon_oi_breakout_v1", "demon_oi_breakout_micro_100")
    else default_profile
)
state_dir = os.path.join(state_root, active_profile)
state_path = os.path.join(state_dir, "state.json")
ledger_path = os.path.join(state_dir, "ledger.jsonl")
st_raw, st_sha = read_opt(state_path)
led_raw, led_sha = read_opt(ledger_path)

ledger_events = []
if led_raw:
    lines = [ln.strip() for ln in led_raw.splitlines() if ln.strip()]
    for ln in lines[-250:]:
        ledger_events.append(json.loads(ln))

out = {
    "host": socket.gethostname(),
    "exportedAtUtc": datetime.datetime.now(tz=datetime.timezone.utc).isoformat(),
    "profile": active_profile,
    "releaseSha256": rel_sha,
    "releaseInfo": rel_info,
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
