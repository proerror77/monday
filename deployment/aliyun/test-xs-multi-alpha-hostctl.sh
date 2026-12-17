#!/usr/bin/env bash
# Offline contract tests for deployment/aliyun/xs-multi-alpha-hostctl.sh and LiveSmall systemd units.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
HOSTCTL="${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-hostctl.sh"

bash -n "$HOSTCTL"

# Verify systemd hardening invariants on tracked units
for svc in \
  "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-rebalance.service" \
  "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-monitor.service"; do
  grep -qx 'User=mondayxs' "$svc"
  grep -qx 'NoNewPrivileges=true' "$svc"
  grep -qx 'ProtectSystem=strict' "$svc"
  grep -qx 'LimitCORE=0' "$svc"
  grep -q '\-\-confirm-live-small' "$svc"
  if grep -q '^\[Install\]' "$svc"; then
    echo "FAIL: service unit must not have [Install] section: $svc" >&2
    exit 1
  fi
done

for tmr in \
  "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-rebalance.timer" \
  "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-monitor.timer"; do
  grep -qx 'Persistent=false' "$tmr"
done

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
TEST_ROOT="${TMP}/root"
TARBALL="${TMP}/release.tar.gz"

# Build deterministic archive from current working tree python/xs_multi_alpha
tar -czf "$TARBALL" -C "$REPO_ROOT" python/__init__.py python/xs_multi_alpha
if command -v sha256sum >/dev/null 2>&1; then
  TAR_SHA=$(sha256sum "$TARBALL" | awk '{print $1}')
else
  TAR_SHA=$(shasum -a 256 "$TARBALL" | awk '{print $1}')
fi
DUMMY_COMMIT="1111111111111111111111111111111111111111"

# Mock systemctl supporting active/enabled state files to prove stage gate & pause stop-services!
MOCK_SYSCTL="${TMP}/mock-systemctl"
MOCK_STATE="${TMP}/sysctl-state"
mkdir -p "$MOCK_STATE"
cat > "$MOCK_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
STATE_DIR="${XS_MOCK_STATE_DIR:?}"
LOG_FILE="${STATE_DIR}/calls.log"
printf '%s\n' "$*" >> "$LOG_FILE"
cmd=${1:-}
shift || true
case "$cmd" in
  daemon-reload) exit 0 ;;
  is-active)
    quiet=false
    if [[ ${1:-} == "--quiet" ]]; then quiet=true; shift; fi
    unit=${1:?}
    st="inactive"
    [[ -f "${STATE_DIR}/${unit}.active" ]] && st=$(cat "${STATE_DIR}/${unit}.active")
    [[ $quiet == false ]] && printf '%s\n' "$st"
    [[ $st == "active" ]] && exit 0 || exit 3
    ;;
  is-enabled)
    quiet=false
    if [[ ${1:-} == "--quiet" ]]; then quiet=true; shift; fi
    unit=${1:?}
    if [[ -f "${STATE_DIR}/${unit}.enabled" ]]; then
      [[ $quiet == false ]] && echo "enabled"
      exit 0
    fi
    [[ $quiet == false ]] && echo "disabled"
    exit 1
    ;;
  disable)
    if [[ ${1:-} == "--now" ]]; then shift; fi
    for u in "$@"; do
      rm -f "${STATE_DIR}/${u}.enabled" "${STATE_DIR}/${u}.active"
    done
    exit 0
    ;;
  stop)
    for u in "$@"; do
      rm -f "${STATE_DIR}/${u}.active"
    done
    exit 0
    ;;
  enable)
    if [[ ${1:-} == "--now" ]]; then shift; fi
    for u in "$@"; do
      echo "enabled" > "${STATE_DIR}/${u}.enabled"
      echo "active" > "${STATE_DIR}/${u}.active"
    done
    exit 0
    ;;
esac
exit 0
MOCK
chmod +x "$MOCK_SYSCTL"

# 1) Bad SHA-256 must fail closed
if bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" \
  "0000000000000000000000000000000000000000000000000000000000000000" "$DUMMY_COMMIT" >/dev/null 2>&1; then
  echo "FAIL: stage accepted mismatched tarball sha256" >&2
  exit 1
fi

# 2) Valid stage succeeds when stopped/disabled, installs units + RELEASE_INFO.json
STAGE_OUT=$(XS_TEST_SYSTEMCTL="$MOCK_SYSCTL" XS_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "xs_multi_alpha_staged", d
assert d["live_timers_enabled"] is False, d
assert d["git_commit"] == sys.argv[2], d
assert d["code_archive_sha256"] == sys.argv[3], d
' "$STAGE_OUT" "$DUMMY_COMMIT" "$TAR_SHA"

# 3) Stage MUST fail BEFORE mutating RELEASE_INFO.json or code if a service or timer is active!
ORIG_REL_SHA=$(shasum -a 256 "${TEST_ROOT}/opt/monday-xs-multi-alpha/RELEASE_INFO.json" | awk '{print $1}')
echo "active" > "${MOCK_STATE}/xs-multi-alpha-live-small-rebalance.service.active"
if XS_TEST_SYSTEMCTL="$MOCK_SYSCTL" XS_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "2222222222222222222222222222222222222222" >/dev/null 2>&1; then
  echo "FAIL: stage succeeded while rebalance service was active!" >&2
  exit 1
fi
AFTER_REL_SHA=$(shasum -a 256 "${TEST_ROOT}/opt/monday-xs-multi-alpha/RELEASE_INFO.json" | awk '{print $1}')
if [[ $ORIG_REL_SHA != "$AFTER_REL_SHA" ]]; then
  echo "FAIL: failed stage mutated RELEASE_INFO.json!" >&2
  exit 1
fi

# 4) Pause MUST stop BOTH timers AND already-running services before reporting paused!
echo "active" > "${MOCK_STATE}/xs-multi-alpha-live-small-monitor.timer.active"
echo "enabled" > "${MOCK_STATE}/xs-multi-alpha-live-small-monitor.timer.enabled"
echo "active" > "${MOCK_STATE}/xs-multi-alpha-live-small-monitor.service.active"
PAUSE_OUT=$(XS_TEST_SYSTEMCTL="$MOCK_SYSCTL" XS_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" pause)
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "xs_multi_alpha_live_small_paused", d
assert d["monitor_timer"] == "inactive", d
assert d["rebalance_timer"] == "inactive", d
assert d["monitor_service"] == "inactive", d
assert d["rebalance_service"] == "inactive", d
' "$PAUSE_OUT"
grep -q '^stop xs-multi-alpha-live-small-rebalance.service xs-multi-alpha-live-small-monitor.service$' "${MOCK_STATE}/calls.log"

# 5) Preflight permission, non-readable envelope (0400), profile mismatch, and shell-injection checks
# Construct synthetic fixture env values dynamically (zero tracked secret literals in repo).
ETC="${TEST_ROOT}/etc/monday-xs-live-small"
chmod 0750 "$ETC"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight passed without secrets.env" >&2
  exit 1
fi

FIX_KEY_NAME="BYBIT_API""_KEY"
FIX_SEC_NAME="BYBIT_API""_SECRET"
FIX_HMAC_NAME="MONDAY_ENVELOPE_HMAC_KEY"
FIX_HMAC_VAL=$(python3 -c 'import hashlib; print(hashlib.sha256(b"hostctl-contract-fixture").hexdigest())')
FIX_REDACT_SENTINEL="fixture-sentinel-not-a-real-cred"

write_fixture_secrets() {
  local api_val=$1
  chmod 0600 "${ETC}/secrets.env" 2>/dev/null || true
  printf '%s=%s\n%s=%s\n%s=%s\n' \
    "$FIX_KEY_NAME" "$api_val" \
    "$FIX_SEC_NAME" "$FIX_REDACT_SENTINEL" \
    "$FIX_HMAC_NAME" "$FIX_HMAC_VAL" > "${ETC}/secrets.env"
}

write_fixture_secrets "fixture-api-id"
echo '{}' > "${ETC}/envelope.json"
chmod 0440 "${ETC}/secrets.env"
chmod 0440 "${ETC}/envelope.json"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted group-readable 0440 secrets.env" >&2
  exit 1
fi

# 0400 envelope.json MUST be rejected because service user mondayxs cannot read it!
chmod 0400 "${ETC}/secrets.env"
chmod 0400 "${ETC}/envelope.json"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted 0400 envelope.json unreadable by mondayxs" >&2
  exit 1
fi

# Signed envelope for wrong profile (main_a_signalnet_3f) MUST be rejected by host preflight!
PYTHONPATH="${REPO_ROOT}" PYTHONDONTWRITEBYTECODE=1 MONDAY_ENVELOPE_HMAC_KEY="$FIX_HMAC_VAL" \
  python3 -m python.xs_multi_alpha.envelope sign \
    --profile main_a_signalnet_3f \
    --account-id "uid-test-mismatch" \
    --max-nav-usd 2500 --max-order-usd 250 --ttl-days 14 \
    --output "${ETC}/envelope.json" >/dev/null
chmod 0440 "${ETC}/envelope.json"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted main_a_signalnet_3f envelope for main_b_allweather_4f service!" >&2
  exit 1
fi

# Unsafe shell injection marker inside secrets.env must NEVER execute!
MARKER="${TMP}/pwned_marker"
write_fixture_secrets "\$(touch ${MARKER})"
chmod 0400 "${ETC}/secrets.env"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted shell metacharacters in secrets.env" >&2
  exit 1
fi
if [[ -e $MARKER ]]; then
  echo "FAIL: secrets.env was shell-evaluated!" >&2
  exit 1
fi

# 6) Activate must fail closed without --confirm-activate
if bash "$HOSTCTL" --test-root "$TEST_ROOT" activate >/dev/null 2>&1; then
  echo "FAIL: activate succeeded without --confirm-activate" >&2
  exit 1
fi

# 7) readonly-export emits valid digests and NEVER leaks any secret from secrets.env
STATE_DIR="${TEST_ROOT}/var/lib/monday-xs-live-small/main_b_allweather_4f"
echo '{"mode":"live_small","equity_usd":2000.0}' > "${STATE_DIR}/state.json"
echo '{"event":"intraday_monitor","action":"ok"}' > "${STATE_DIR}/ledger.jsonl"
EXPORT_OUT=$(bash "$HOSTCTL" --test-root "$TEST_ROOT" readonly-export)
python3 -c '
import json, sys
raw = sys.argv[1]
assert sys.argv[2] not in raw
assert sys.argv[3] not in raw
d = json.loads(raw)
assert d["releaseSha256"] and len(d["releaseSha256"]) == 64
assert d["stateSha256"] and len(d["stateSha256"]) == 64
assert d["ledgerSha256"] and len(d["ledgerSha256"]) == 64
assert d["state"]["equity_usd"] == 2000.0
assert len(d["ledgerEvents"]) == 1
' "$EXPORT_OUT" "$FIX_REDACT_SENTINEL" "$FIX_HMAC_VAL"

echo "PASS: xs-multi-alpha-hostctl.sh contract tests passed"
