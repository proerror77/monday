#!/usr/bin/env bash
# Fail-closed host controller for isolated Aliyun Tokyo deep_wick_live LiveSmall deployment.
#
# Invariants:
#   - `stage` accepts `--profile <deep_wick_180_micro|deep_wick_200_micro|deep_wick_180_3x|deep_wick_180_3x_lev|deep_wick_180_5x|deep_wick_gbdt_v2_p2_100|deep_wick_gbdt_v2_p6_100>` (default `deep_wick_180_micro`),
#     verifies service is stopped AND disabled BEFORE any filesystem mutation, validates the staged native Rust
#     `bin/monday-deep-wick-live` binary via `verify-spec`, validates pinned `models/strategy_b_gbdt_v2.json`
#     SHA-256 for GBDT v2 profiles, renders the service unit, and NEVER enables live trading.
#   - `preflight` resolves staged profile from RELEASE_INFO.json, verifies installed systemd service matches
#     that profile, enforces strict ownership/permissions (root:root 0400 secrets.env, root:mondaydw 0440/0640
#     envelope.json, 0750 etc_dir), parses secrets.env in Python without shell eval, and runs read-only
#     Bybit V5 account & instrument checks (0 orders, 0 mutations).
#   - `activate` requires `--confirm-activate` and passing `preflight`.
#   - `pause` stops and disables the service and verifies stopped/disabled.
#   - `flatten` requires `--confirm-flatten`, stops/disables the service first, then cancels all open orders
#     and flattens all open positions via reduce-only IOC orders while latching emergency_paused=true.
#   - `readonly-export` never reads secrets.env or envelope.json.

set -euo pipefail

SCRIPT_PATH="${BASH_SOURCE[0]}"
while [[ -L $SCRIPT_PATH ]]; do
  LINK_DIR=$(cd -P "$(dirname "$SCRIPT_PATH")" && pwd)
  SCRIPT_PATH=$(readlink "$SCRIPT_PATH")
  [[ $SCRIPT_PATH != /* ]] && SCRIPT_PATH="${LINK_DIR}/${SCRIPT_PATH}"
done
SCRIPT_DIR=$(cd -P "$(dirname "$SCRIPT_PATH")" && pwd)

SERVICE_PROFILE="deep_wick_180_micro"
SERVICE_USER="mondaydw"
SERVICE_UNIT="deep-wick-live-small.service"
GBDT_V2_MODEL_REL_PATH="models/strategy_b_gbdt_v2.json"
GBDT_V2_MODEL_SHA256="409dbab56900f6d5d5ff0d982baedb0107f7ce83a64da2bc2a9b85aa91cd01da"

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
  if [[ -n ${DW_TEST_SYSTEMCTL:-} ]]; then
    SYSTEMCTL_BIN=$DW_TEST_SYSTEMCTL
  fi
fi

if [[ -n $TEST_ROOT ]]; then
  APP_DIR="${TEST_ROOT}/opt/monday-deep-wick-live"
  STATE_ROOT="${TEST_ROOT}/var/lib/monday-deep-wick-live-small"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"
  ETC_DIR="${TEST_ROOT}/etc/monday-deep-wick-live-small"
  SYSTEMD_DIR="${TEST_ROOT}/etc/systemd/system"
  NEEDRESTART_DIR="${TEST_ROOT}/etc/needrestart"
else
  APP_DIR="/opt/monday-deep-wick-live"
  STATE_ROOT="/var/lib/monday-deep-wick-live-small"
  STATE_DIR="${STATE_ROOT}/${SERVICE_PROFILE}"
  ETC_DIR="/etc/monday-deep-wick-live-small"
  SYSTEMD_DIR="/etc/systemd/system"
  NEEDRESTART_DIR="/etc/needrestart"
fi

SECRETS_FILE="${ETC_DIR}/secrets.env"
ENVELOPE_FILE="${ETC_DIR}/envelope.json"
TMP_STAGE=""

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

should_use_systemctl() {
  [[ -z $TEST_ROOT || -n ${DW_TEST_SYSTEMCTL:-} ]]
}

is_gbdt_v2_profile() {
  case "${1:-}" in
    deep_wick_gbdt_v2_p2_100|deep_wick_gbdt_v2_p6_100) return 0 ;;
    *) return 1 ;;
  esac
}

validate_profile_name() {
  local prof=${1:-}
  case "$prof" in
    deep_wick_180_micro|deep_wick_200_micro|deep_wick_180_3x|deep_wick_180_3x_lev|deep_wick_180_5x|deep_wick_gbdt_v2_p2_100|deep_wick_gbdt_v2_p6_100) return 0 ;;
    *)
      echo "ERROR: unsupported profile '$prof' (allowed: deep_wick_180_micro, deep_wick_200_micro, deep_wick_180_3x, deep_wick_180_3x_lev, deep_wick_180_5x, deep_wick_gbdt_v2_p2_100, deep_wick_gbdt_v2_p6_100)" >&2
      exit 2
      ;;
  esac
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
      echo "ERROR: unit $unit is not stopped (state=${out}); run pause before proceeding" >&2
      return 2
      ;;
    *)
      echo "ERROR: failed to verify active state for $unit (rc=${rc}, stdout='${out}', stderr='${err}')" >&2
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
      echo "ERROR: unit $unit is enabled (state=${out}); run pause before proceeding" >&2
      return 2
      ;;
    "")
      if [[ ! -e "${SYSTEMD_DIR}/${unit}" && ( $rc -eq 1 || $rc -eq 4 ) && $err == *"Failed to get unit file state for ${unit}: No such file or directory"* ]]; then
        printf '%s\n' "not-found"
        return 0
      fi
      echo "ERROR: failed to verify enabled state for $unit (rc=${rc}, stderr='${err}')" >&2
      return 2
      ;;
    *)
      echo "ERROR: failed to verify enabled state for $unit (rc=${rc}, stdout='${out}', stderr='${err}')" >&2
      return 2
      ;;
  esac
}

assert_service_stopped_and_disabled() {
  if ! should_use_systemctl; then
    return 0
  fi
  query_unit_active_state "$SERVICE_UNIT" >/dev/null
  query_unit_enabled_state "$SERVICE_UNIT" >/dev/null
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
    with os.fdopen(fd, "r", encoding="utf-8") as fp:
        d = json.load(fp)
    p = str(d.get("profile") or "").strip()
    if p not in (
        "deep_wick_180_micro",
        "deep_wick_200_micro",
        "deep_wick_180_3x",
        "deep_wick_180_3x_lev",
        "deep_wick_180_5x",
        "deep_wick_gbdt_v2_p2_100",
        "deep_wick_gbdt_v2_p6_100",
    ):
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

verify_installed_service_matches_profile() {
  local prof=$1
  local unit_path="${SYSTEMD_DIR}/${SERVICE_UNIT}"
  if [[ -L $unit_path || ! -f $unit_path ]]; then
    echo "ERROR: missing installed systemd unit ${unit_path}; run stage first" >&2
    exit 2
  fi
  if ! grep -Eq "^ExecStart=.*--profile ${prof} --state-dir /var/lib/monday-deep-wick-live-small/${prof}( |$)" "$unit_path"; then
    echo "ERROR: installed unit ${unit_path} does not match staged profile ${prof}" >&2
    exit 2
  fi
  if is_gbdt_v2_profile "$prof"; then
    if ! grep -Eq "^ExecStart=.*--model-path /opt/monday-deep-wick-live/${GBDT_V2_MODEL_REL_PATH}( |$)" "$unit_path"; then
      echo "ERROR: installed unit ${unit_path} missing --model-path for GBDT v2 profile ${prof}" >&2
      exit 2
    fi
  fi
}

run_with_validated_secrets() {
  local subcmd=$1
  shift
  PYTHONDONTWRITEBYTECODE=1 python3 - \
    "$APP_DIR" "$ETC_DIR" "$SECRETS_FILE" "$ENVELOPE_FILE" "$STATE_DIR" "${TEST_ROOT:-}" "$SERVICE_PROFILE" "$SERVICE_USER" "$subcmd" "$@" <<'PY'
import grp
import json
import os
import pwd
import stat
import subprocess
import sys

app_dir, etc_dir, secrets_file, envelope_file, state_dir, test_root, svc_profile, svc_user, subcmd = sys.argv[1:10]
extra_args = sys.argv[10:]
in_prod = (test_root == "")

def fail(msg: str) -> None:
    print(json.dumps({"event": "hostctl_rejected", "error": msg}, indent=2), file=sys.stderr)
    raise SystemExit(2)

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
    **parsed,
}
bin_path = os.path.join(app_dir, "bin", "monday-deep-wick-live")
if os.path.islink(bin_path) or not os.path.isfile(bin_path):
    fail(f"missing or unsafe runtime binary: {bin_path}")
model_args = []
if subcmd == "preflight" and svc_profile in ("deep_wick_gbdt_v2_p2_100", "deep_wick_gbdt_v2_p6_100"):
    model_path = os.path.join(app_dir, "models", "strategy_b_gbdt_v2.json")
    if os.path.islink(model_path) or not os.path.isfile(model_path):
        fail(f"missing or unsafe GBDT v2 model file: {model_path}")
    model_args = ["--model-path", model_path]
cmd = [
    bin_path,
    subcmd,
    "--profile",
    svc_profile,
    "--envelope",
    envelope_file,
    "--state-dir",
    state_dir,
    *model_args,
    *extra_args,
]
run_kwargs = {"env": env, "capture_output": True, "text": True}
if in_prod:
    # Drop privileges to unprivileged service account BEFORE executing runner so root never
    # writes into or follows symlinks inside the service-writable state directory.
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
    echo "Usage: $0 stage [--profile deep_wick_180_micro|deep_wick_200_micro|deep_wick_180_3x|deep_wick_180_3x_lev|deep_wick_180_5x] <release-tarball> <expected-sha256> <git-commit-40hex>" >&2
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

  assert_service_stopped_and_disabled

  TMP_STAGE=$(mktemp -d)
  chmod 0700 "$TMP_STAGE"
  trap '[[ -n ${TMP_STAGE:-} ]] && rm -rf "$TMP_STAGE"' EXIT

  # Open the release tarball ONCE (O_NOFOLLOW + fstat S_ISREG), stream into a private 0700 temp copy
  # while computing SHA-256 on the exact same bytes, verify digest, and extract from that immutable copy!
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
  if [[ -L "$TMP_STAGE/bin/monday-deep-wick-live" || ! -f "$TMP_STAGE/bin/monday-deep-wick-live" ]]; then
    echo "ERROR: archive missing required regular binary bin/monday-deep-wick-live" >&2
    exit 2
  fi
  chmod 0750 "$TMP_STAGE/bin/monday-deep-wick-live"

  local binary_sha
  binary_sha=$(sha256_file "$TMP_STAGE/bin/monday-deep-wick-live")

  local staged_model_sha=""
  if is_gbdt_v2_profile "$SERVICE_PROFILE"; then
    local staged_model_src="${TMP_STAGE}/${GBDT_V2_MODEL_REL_PATH}"
    if [[ -L $staged_model_src || ! -f $staged_model_src ]]; then
      echo "ERROR: GBDT v2 profile '${SERVICE_PROFILE}' requires regular model file ${GBDT_V2_MODEL_REL_PATH} in release archive" >&2
      exit 2
    fi
    staged_model_sha=$(sha256_file "$staged_model_src")
    if [[ $staged_model_sha != "$GBDT_V2_MODEL_SHA256" ]]; then
      echo "ERROR: GBDT v2 model SHA-256 mismatch: got ${staged_model_sha}, expected ${GBDT_V2_MODEL_SHA256}" >&2
      exit 2
    fi
  fi

  # Verify the native Rust binary executes cleanly and matches the requested profile BEFORE promoting.
  local spec_sha
  spec_sha=$("$TMP_STAGE/bin/monday-deep-wick-live" verify-spec --profile "$SERVICE_PROFILE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["spec_sha256"])')
  if [[ ! $spec_sha =~ ^[a-f0-9]{64}$ ]]; then
    echo "ERROR: monday-deep-wick-live verify-spec returned invalid spec_sha256: $spec_sha" >&2
    exit 2
  fi

  assert_service_stopped_and_disabled

  if [[ -z $TEST_ROOT ]]; then
    if ! id -u "$SERVICE_USER" >/dev/null 2>&1; then
      useradd --system --no-create-home --shell /usr/sbin/nologin "$SERVICE_USER"
    fi
  fi

  # Atomically verify/create/own APP_DIR, ETC_DIR, STATE_ROOT (root:mondaydw 0750), and STATE_DIR
  # (mondaydw:mondaydw 0750) strictly via dirfd + O_DIRECTORY|O_NOFOLLOW + fstat + fchown + fchmod!
  PYTHONDONTWRITEBYTECODE=1 python3 - \
    "$APP_DIR" "$STATE_ROOT" "$SERVICE_PROFILE" "$ETC_DIR" "$SYSTEMD_DIR" "$SERVICE_USER" "${TEST_ROOT:-}" <<'PY'
import grp, os, pwd, stat, sys

app_dir, state_root, profile, etc_dir, systemd_dir, svc_user, test_root = sys.argv[1:8]
in_prod = (test_root == "")
O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
O_DIRECTORY = getattr(os, "O_DIRECTORY", 0)

svc_uid = svc_gid = 0
if in_prod:
    pw = pwd.getpwnam(svc_user)
    svc_uid = pw.pw_uid
    svc_gid = grp.getgrnam(svc_user).gr_gid

def open_parent_dir(path: str) -> int:
    parent = os.path.dirname(path)
    if not in_prod:
        os.makedirs(parent, exist_ok=True)
    return os.open(parent, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW)

def ensure_dir_at(parent_fd: int, name: str, uid: int, gid: int, mode: int) -> int:
    try:
        os.mkdir(name, mode, dir_fd=parent_fd)
    except FileExistsError:
        pass
    dfd = os.open(name, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW, dir_fd=parent_fd)
    try:
        st = os.fstat(dfd)
        if not stat.S_ISDIR(st.st_mode):
            raise OSError(f"not a directory: {name}")
        if in_prod:
            os.fchown(dfd, uid, gid)
            os.fchmod(dfd, mode)
        else:
            os.fchmod(dfd, mode)
    except Exception:
        os.close(dfd)
        raise
    return dfd

try:
    for target_path, uid, gid, mode in (
        (app_dir, 0, svc_gid, 0o750),
        (etc_dir, 0, svc_gid, 0o750),
        (systemd_dir, 0, 0, 0o755),
    ):
        pfd = open_parent_dir(target_path)
        try:
            dfd = ensure_dir_at(pfd, os.path.basename(target_path), uid, gid, mode)
            os.close(dfd)
        finally:
            os.close(pfd)

    # Keep STATE_ROOT strictly root-owned (root:mondaydw 0750) so service user cannot swap STATE_DIR,
    # then atomically verify & own STATE_DIR via openat(state_root_fd, profile, O_DIRECTORY|O_NOFOLLOW).
    sr_parent_fd = open_parent_dir(state_root)
    try:
        sr_fd = ensure_dir_at(sr_parent_fd, os.path.basename(state_root), 0, svc_gid, 0o750)
        try:
            sd_fd = ensure_dir_at(sr_fd, profile, svc_uid, svc_gid, 0o750)
            os.close(sd_fd)
        finally:
            os.close(sr_fd)
    finally:
        os.close(sr_parent_fd)
except OSError as exc:
    print(f"ERROR: refusing unsafe or symlinked staging directory: {exc}", file=sys.stderr)
    raise SystemExit(2)
PY

  for chk_path in "${APP_DIR}/bin" "${APP_DIR}/models" "${APP_DIR}/python" "${APP_DIR}/RELEASE_INFO.json"; do
    if [[ -L $chk_path ]]; then
      echo "ERROR: refusing to operate on symlink path: $chk_path" >&2
      exit 2
    fi
  done

  rm -rf "${APP_DIR:?}/python" "${APP_DIR:?}/bin" "${APP_DIR:?}/models"
  mkdir -p "${APP_DIR}/bin"
  install -m 0750 "$TMP_STAGE/bin/monday-deep-wick-live" "${APP_DIR}/bin/monday-deep-wick-live"
  if is_gbdt_v2_profile "$SERVICE_PROFILE"; then
    mkdir -p "${APP_DIR}/models"
    install -m 0640 "${TMP_STAGE}/${GBDT_V2_MODEL_REL_PATH}" "${APP_DIR}/${GBDT_V2_MODEL_REL_PATH}"
  fi

  local staged_at
  staged_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  local model_json_field=""
  if [[ -n $staged_model_sha ]]; then
    model_json_field=$(printf ',\n  "model_sha256": "%s"' "$staged_model_sha")
  fi
  cat > "${APP_DIR}/RELEASE_INFO.json" <<EOF
{
  "binary_sha256": "${binary_sha}",
  "code_archive_sha256": "${actual_sha}",
  "git_commit": "${git_commit}",
  "mode": "live_small"${model_json_field},
  "profile": "${SERVICE_PROFILE}",
  "repo": "proerror77/monday",
  "runtime": "rust",
  "spec_sha256": "${spec_sha}",
  "staged_at_utc": "${staged_at}"
}
EOF

  sed "s/deep_wick_180_micro/${SERVICE_PROFILE}/g" "${SCRIPT_DIR}/${SERVICE_UNIT}" > "${TMP_STAGE}/${SERVICE_UNIT}"
  if is_gbdt_v2_profile "$SERVICE_PROFILE"; then
    sed "s|--confirm-live-small|--model-path /opt/monday-deep-wick-live/${GBDT_V2_MODEL_REL_PATH} --confirm-live-small|g" \
      "${TMP_STAGE}/${SERVICE_UNIT}" > "${TMP_STAGE}/${SERVICE_UNIT}.gbdt"
    mv "${TMP_STAGE}/${SERVICE_UNIT}.gbdt" "${TMP_STAGE}/${SERVICE_UNIT}"
  fi
  install -m 0644 "${TMP_STAGE}/${SERVICE_UNIT}" "${SYSTEMD_DIR}/${SERVICE_UNIT}"

  # When Ubuntu needrestart is installed on the host, exempt deep-wick-live-small.service from
  # unattended-upgrades auto-restarts using dirfd + O_NOFOLLOW atomic replace (fail closed on symlinks).
  local needrestart_installed
  needrestart_installed=$(PYTHONDONTWRITEBYTECODE=1 python3 - "$NEEDRESTART_DIR" "${TEST_ROOT:-}" <<'PY'
import errno, os, stat, sys

nr_dir, test_root = sys.argv[1:3]
in_prod = (test_root == "")
O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
O_DIRECTORY = getattr(os, "O_DIRECTORY", 0)

conf_name = "90-monday-deep-wick-live-small.conf"
conf_body = (
    "# Managed by deep-wick-hostctl: prevent unattended-upgrades needrestart from interrupting live trading.\n"
    "$nrconf{override_rc}{qr(^deep-wick-live-small(?:\\.service)?$)} = 0;\n"
).encode("utf-8")

parent_dir = os.path.dirname(nr_dir)
nr_base = os.path.basename(nr_dir)
try:
    pfd = os.open(parent_dir, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
except FileNotFoundError:
    print("false")
    raise SystemExit(0)

try:
    try:
        nr_fd = os.open(nr_base, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW, dir_fd=pfd)
    except FileNotFoundError:
        print("false")
        raise SystemExit(0)
    try:
        try:
            cd_fd = os.open("conf.d", os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW, dir_fd=nr_fd)
        except FileNotFoundError:
            print("false")
            raise SystemExit(0)
        try:
            if in_prod:
                for label, dfd in (("needrestart", nr_fd), ("needrestart/conf.d", cd_fd)):
                    dst = os.fstat(dfd)
                    if dst.st_uid != 0 or (dst.st_mode & 0o022) != 0:
                        print(f"ERROR: refusing insecure ownership/mode on {label}", file=sys.stderr)
                        raise SystemExit(2)
            try:
                existing_st = os.lstat(conf_name, dir_fd=cd_fd)
                if stat.S_ISLNK(existing_st.st_mode) or not stat.S_ISREG(existing_st.st_mode):
                    print(f"ERROR: refusing unsafe needrestart override target: {nr_dir}/conf.d/{conf_name}", file=sys.stderr)
                    raise SystemExit(2)
            except FileNotFoundError:
                pass
            tmp_name = f".{conf_name}.tmp.{os.getpid()}"
            tfd = os.open(tmp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | O_NOFOLLOW, 0o644, dir_fd=cd_fd)
            try:
                with os.fdopen(tfd, "wb") as fp:
                    tfd = -1
                    fp.write(conf_body)
                    fp.flush()
                    os.fsync(fp.fileno())
                    if in_prod:
                        os.fchown(fp.fileno(), 0, 0)
                    os.fchmod(fp.fileno(), 0o644)
                os.replace(tmp_name, conf_name, src_dir_fd=cd_fd, dst_dir_fd=cd_fd)
            except Exception:
                try:
                    os.unlink(tmp_name, dir_fd=cd_fd)
                except OSError:
                    pass
                raise
            finally:
                if tfd >= 0:
                    os.close(tfd)
            print("true")
        finally:
            os.close(cd_fd)
    finally:
        os.close(nr_fd)
except OSError as exc:
    if exc.errno in (errno.ELOOP, errno.ENOTDIR):
        print(f"ERROR: refusing symlinked or non-directory needrestart path ({nr_dir}): {exc}", file=sys.stderr)
        raise SystemExit(2)
    raise
finally:
    os.close(pfd)
PY
)

  if [[ -z $TEST_ROOT ]]; then
    # Harden staged APP_DIR tree via O_NOFOLLOW + fchown/fchmod (strictly read-only to mondaydw).
    PYTHONDONTWRITEBYTECODE=1 python3 - "$APP_DIR" "$SERVICE_USER" <<'PY'
import grp, os, stat, sys

app_dir, svc_user = sys.argv[1:3]
svc_gid = grp.getgrnam(svc_user).gr_gid
O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
O_DIRECTORY = getattr(os, "O_DIRECTORY", 0)

def harden_tree(dfd: int) -> None:
    os.fchown(dfd, 0, svc_gid)
    os.fchmod(dfd, 0o750)
    with os.scandir(dfd) as it:
        entries = list(it)
    for entry in entries:
        st = os.lstat(entry.name, dir_fd=dfd)
        if stat.S_ISLNK(st.st_mode):
            raise OSError(f"unexpected symlink in staged APP_DIR: {entry.name}")
        if stat.S_ISDIR(st.st_mode):
            sub_fd = os.open(entry.name, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW, dir_fd=dfd)
            try:
                harden_tree(sub_fd)
            finally:
                os.close(sub_fd)
        elif stat.S_ISREG(st.st_mode):
            ffd = os.open(entry.name, os.O_RDONLY | O_NOFOLLOW, dir_fd=dfd)
            try:
                os.fchown(ffd, 0, svc_gid)
                mode = 0o750 if entry.name == "monday-deep-wick-live" else 0o640
                os.fchmod(ffd, mode)
            finally:
                os.close(ffd)

root_fd = os.open(app_dir, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
try:
    harden_tree(root_fd)
finally:
    os.close(root_fd)
PY
  fi
  if should_use_systemctl; then
    "$SYSTEMCTL_BIN" daemon-reload
    assert_service_stopped_and_disabled
  fi

  cat <<EOF
{
  "event": "deep_wick_staged",
  "app_dir": "${APP_DIR}",
  "state_dir": "${STATE_DIR}",
  "profile": "${SERVICE_PROFILE}",
  "git_commit": "${git_commit}",
  "runtime": "rust",
  "binary_sha256": "${binary_sha}",
  "code_archive_sha256": "${actual_sha}",
  "spec_sha256": "${spec_sha}",
  "live_service_enabled": false,
  "needrestart_override_installed": ${needrestart_installed},
  "staged_at_utc": "${staged_at}"
}
EOF
}

cmd_preflight() {
  local extra=()
  while (($#)); do
    case "$1" in
      --allow-existing-positions) extra+=("--allow-existing-positions"); shift ;;
      *) echo "ERROR: unknown preflight option: $1" >&2; exit 2 ;;
    esac
  done
  if [[ -L "${APP_DIR}/bin/monday-deep-wick-live" || ! -x "${APP_DIR}/bin/monday-deep-wick-live" ]]; then
    echo "ERROR: monday-deep-wick-live binary not staged at ${APP_DIR}/bin/monday-deep-wick-live; run stage first" >&2
    exit 2
  fi
  resolve_staged_profile
  verify_installed_service_matches_profile "$SERVICE_PROFILE"
  run_with_validated_secrets preflight "${extra[@]}"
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
    "$SYSTEMCTL_BIN" enable --now "$SERVICE_UNIT"
    local active_state
    active_state=$("$SYSTEMCTL_BIN" is-active "$SERVICE_UNIT")
    if [[ $active_state != "active" ]]; then
      echo "ERROR: expected ${SERVICE_UNIT} active after enable, got ${active_state}" >&2
      exit 2
    fi
  fi
  cat <<EOF
{
  "event": "deep_wick_live_small_activated",
  "profile": "${SERVICE_PROFILE}",
  "service": "${SERVICE_UNIT}",
  "service_state": "active",
  "activated_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
}

cmd_pause() {
  require_root_in_prod
  local svc_state="inactive" svc_enabled="disabled"
  if should_use_systemctl; then
    "$SYSTEMCTL_BIN" disable --now "$SERVICE_UNIT" >/dev/null 2>&1 || true
    svc_state=$(query_unit_active_state "$SERVICE_UNIT")
    svc_enabled=$(query_unit_enabled_state "$SERVICE_UNIT")
  fi
  cat <<EOF
{
  "event": "deep_wick_live_small_paused",
  "service": "${SERVICE_UNIT}",
  "service_state": "${svc_state}",
  "service_enabled": "${svc_enabled}",
  "paused_at_utc": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
EOF
}

cmd_flatten() {
  require_root_in_prod
  local confirmed=false
  local reason="operator_requested_flatten"
  while (($#)); do
    case "$1" in
      --confirm-flatten) confirmed=true; shift ;;
      --reason) reason=${2:-$reason}; shift 2 || { echo "ERROR: --reason requires value" >&2; exit 2; } ;;
      *) echo "ERROR: unknown flatten option: $1" >&2; exit 2 ;;
    esac
  done
  if [[ $confirmed != true ]]; then
    echo "ERROR: flatten requires explicit --confirm-flatten flag" >&2
    exit 2
  fi
  cmd_pause >/dev/null
  resolve_staged_profile
  run_with_validated_secrets flatten --confirm-live-small --reason "$reason"
}

cmd_readonly_export() {
  resolve_staged_profile
  PYTHONDONTWRITEBYTECODE=1 python3 - "$APP_DIR" "$STATE_DIR" "$SERVICE_PROFILE" <<'PY'
import hashlib, json, os, stat, sys
app_dir, state_dir, profile = sys.argv[1:4]
O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
O_DIRECTORY = getattr(os, "O_DIRECTORY", 0)

def safe_read_bytes(parent: str, name: str):
    try:
        dfd = os.open(parent, os.O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
    except OSError:
        return None
    try:
        fd = os.open(name, os.O_RDONLY | O_NOFOLLOW, dir_fd=dfd)
    except OSError:
        os.close(dfd)
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            os.close(fd)
            return None
        with os.fdopen(fd, "rb") as fp:
            return fp.read()
    finally:
        os.close(dfd)

rel_b = safe_read_bytes(app_dir, "RELEASE_INFO.json")
st_b = safe_read_bytes(state_dir, "status.json")
led_b = safe_read_bytes(state_dir, "ledger.jsonl")
events = []
if led_b is not None:
    lines = [l.strip() for l in led_b.decode("utf-8").splitlines() if l.strip()]
    events = [json.loads(l) for l in lines[-40:]]
print(json.dumps({
    "profile": profile,
    "releaseSha256": hashlib.sha256(rel_b).hexdigest() if rel_b is not None else None,
    "releaseInfo": json.loads(rel_b.decode("utf-8")) if rel_b is not None else None,
    "statusSha256": hashlib.sha256(st_b).hexdigest() if st_b is not None else None,
    "status": json.loads(st_b.decode("utf-8")) if st_b is not None else None,
    "ledgerSha256": hashlib.sha256(led_b).hexdigest() if led_b is not None else None,
    "recentLedgerEvents": events,
}, sort_keys=True))
PY
}

CMD=${1:-}
shift || true
case "$CMD" in
  stage) cmd_stage "$@" ;;
  preflight) cmd_preflight "$@" ;;
  activate) cmd_activate "$@" ;;
  pause) cmd_pause "$@" ;;
  flatten) cmd_flatten "$@" ;;
  readonly-export) cmd_readonly_export "$@" ;;
  *)
    echo "Usage: $0 [--test-root <dir>] stage|preflight|activate|pause|flatten|readonly-export ..." >&2
    exit 2
    ;;
esac
