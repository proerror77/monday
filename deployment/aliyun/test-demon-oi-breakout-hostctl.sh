#!/usr/bin/env bash
# Offline contract tests for deployment/aliyun/demon-oi-breakout-hostctl.sh and LiveSmall systemd units.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
HOSTCTL="${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-hostctl.sh"

bash -n "$HOSTCTL"

# Verify systemd hardening invariants on tracked units
for svc in \
  "${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-live-small-scan.service" \
  "${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-live-small-monitor.service"; do
  grep -qx 'User=mondaydemon' "$svc"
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
  "${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-live-small-scan.timer" \
  "${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-live-small-monitor.timer"; do
  grep -qx 'Persistent=false' "$tmr"
done

CAL_SPEC=$(awk -F= '/^OnCalendar=/{print $2}' "${REPO_ROOT}/deployment/aliyun/demon-oi-breakout-live-small-scan.timer")
[[ $CAL_SPEC == "*-*-* 00,04,08,12,16,20:02:00 UTC" ]]
if command -v systemd-analyze >/dev/null 2>&1; then
  systemd-analyze calendar "$CAL_SPEC" >/dev/null
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
TEST_ROOT="${TMP}/root"
TARBALL="${TMP}/release.tar.gz"

COPYFILE_DISABLE=1 tar -czf "$TARBALL" -C "$REPO_ROOT" python/__init__.py python/demon_oi_breakout
if command -v sha256sum >/dev/null 2>&1; then
  TAR_SHA=$(sha256sum "$TARBALL" | awk '{print $1}')
else
  TAR_SHA=$(shasum -a 256 "$TARBALL" | awk '{print $1}')
fi
DUMMY_COMMIT="1111111111111111111111111111111111111111"

MOCK_SYSCTL="${TMP}/mock-systemctl"
MOCK_STATE="${TMP}/sysctl-state"
mkdir -p "$MOCK_STATE"
cat > "$MOCK_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
STATE_DIR="${DEMON_MOCK_STATE_DIR:?}"
printf '%s\n' "$*" >> "${STATE_DIR}/calls.log"
cmd=${1:-}
shift || true
case "$cmd" in
  daemon-reload) exit 0 ;;
  is-active)
    unit=${1:?}
    st="inactive"
    [[ -f "${STATE_DIR}/${unit}.active" ]] && st=$(cat "${STATE_DIR}/${unit}.active")
    printf '%s\n' "$st"
    [[ $st == "active" ]] && exit 0 || exit 3
    ;;
  is-enabled)
    unit=${1:?}
    if [[ -f "${STATE_DIR}/${unit}.enabled" ]]; then
      echo "enabled"
      exit 0
    fi
    echo "disabled"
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
STAGE_OUT=$(DEMON_TEST_SYSTEMCTL="$MOCK_SYSCTL" DEMON_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "demon_oi_breakout_staged", d
assert d["profile"] == "demon_oi_breakout_v1", d
assert d["live_timers_enabled"] is False, d
' "$STAGE_OUT"

# 3) Stage fails closed while a service is active without mutating RELEASE_INFO.json
ORIG_REL_SHA=$(shasum -a 256 "${TEST_ROOT}/opt/monday-demon-oi-breakout/RELEASE_INFO.json" | awk '{print $1}')
echo "active" > "${MOCK_STATE}/demon-oi-breakout-live-small-scan.service.active"
if DEMON_TEST_SYSTEMCTL="$MOCK_SYSCTL" DEMON_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "2222222222222222222222222222222222222222" >/dev/null 2>&1; then
  echo "FAIL: stage succeeded while scan service was active" >&2
  exit 1
fi
AFTER_REL_SHA=$(shasum -a 256 "${TEST_ROOT}/opt/monday-demon-oi-breakout/RELEASE_INFO.json" | awk '{print $1}')
[[ $ORIG_REL_SHA == "$AFTER_REL_SHA" ]]

# 4) Pause stops timers AND active services
echo "active" > "${MOCK_STATE}/demon-oi-breakout-live-small-monitor.timer.active"
echo "enabled" > "${MOCK_STATE}/demon-oi-breakout-live-small-monitor.timer.enabled"
PAUSE_OUT=$(DEMON_TEST_SYSTEMCTL="$MOCK_SYSCTL" DEMON_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$TEST_ROOT" pause)
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "demon_oi_breakout_live_small_paused", d
assert d["scan_service"] == "inactive", d
assert d["monitor_timer"] == "inactive", d
' "$PAUSE_OUT"

# 5) Preflight permission, profile-mismatch, and shell-injection checks
ETC="${TEST_ROOT}/etc/monday-demon-oi-breakout-live-small"
chmod 0750 "$ETC"
FIX_KEY_NAME="BYBIT_API""_KEY"
FIX_SEC_NAME="BYBIT_API""_SECRET"
FIX_HMAC_NAME="MONDAY_ENVELOPE_HMAC_KEY"
FIX_HMAC_VAL=$(python3 -c 'import hashlib; print(hashlib.sha256(b"demon-hostctl-fixture").hexdigest())')
FIX_SENTINEL="fixture-demon-secret-sentinel"

printf '%s=%s\n%s=%s\n%s=%s\n' \
  "$FIX_KEY_NAME" "fixture-api-id" \
  "$FIX_SEC_NAME" "$FIX_SENTINEL" \
  "$FIX_HMAC_NAME" "$FIX_HMAC_VAL" > "${ETC}/secrets.env"
chmod 0400 "${ETC}/secrets.env"

# Wrong profile envelope (micro_100 vs v1) MUST fail preflight closed
PYTHONPATH="${REPO_ROOT}" PYTHONDONTWRITEBYTECODE=1 MONDAY_ENVELOPE_HMAC_KEY="$FIX_HMAC_VAL" \
  python3 -m python.demon_oi_breakout.envelope sign \
    --profile demon_oi_breakout_micro_100 \
    --account-id "uid-demon-test" \
    --max-nav-usd 150 --max-order-usd 40 --ttl-days 14 \
    --output "${ETC}/envelope.json" >/dev/null
chmod 0440 "${ETC}/envelope.json"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted micro_100 envelope for v1 service" >&2
  exit 1
fi

# Shell injection marker in secrets.env MUST never execute
MARKER="${TMP}/pwned_marker"
chmod 0600 "${ETC}/secrets.env"
# shellcheck disable=SC2016 # Literal $(...) payload tests that preflight never expands shell metacharacters.
printf '%s=$(touch %s)\n%s=%s\n%s=%s\n' \
  "$FIX_KEY_NAME" "$MARKER" \
  "$FIX_SEC_NAME" "$FIX_SENTINEL" \
  "$FIX_HMAC_NAME" "$FIX_HMAC_VAL" > "${ETC}/secrets.env"
chmod 0400 "${ETC}/secrets.env"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted shell metacharacters in secrets.env" >&2
  exit 1
fi
[[ ! -e $MARKER ]]

# 6) Activate fails closed without --confirm-activate
if bash "$HOSTCTL" --test-root "$TEST_ROOT" activate >/dev/null 2>&1; then
  echo "FAIL: activate succeeded without --confirm-activate" >&2
  exit 1
fi

# 7) Micro-100 profile staging & readonly-export never leaks secrets
MICRO_ROOT="${TMP}/micro100"
MICRO_OUT=$(DEMON_TEST_SYSTEMCTL="$MOCK_SYSCTL" DEMON_MOCK_STATE_DIR="$MOCK_STATE" \
  bash "$HOSTCTL" --test-root "$MICRO_ROOT" stage --profile demon_oi_breakout_micro_100 "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["profile"] == "demon_oi_breakout_micro_100", d
assert d["state_dir"].endswith("/demon_oi_breakout_micro_100"), d
' "$MICRO_OUT"
grep -Eq '^ExecStart=.*--profile demon_oi_breakout_micro_100 --state-dir /var/lib/monday-demon-oi-breakout-live-small/demon_oi_breakout_micro_100 ' \
  "${MICRO_ROOT}/etc/systemd/system/demon-oi-breakout-live-small-scan.service"
echo '{"mode":"live_small","profile":"demon_oi_breakout_micro_100","equity_usd":95.0}' \
  > "${MICRO_ROOT}/var/lib/monday-demon-oi-breakout-live-small/demon_oi_breakout_micro_100/state.json"
EXP=$(bash "$HOSTCTL" --test-root "$MICRO_ROOT" readonly-export)
python3 -c '
import json, sys
raw = sys.argv[1]
assert sys.argv[2] not in raw
d = json.loads(raw)
assert d["profile"] == "demon_oi_breakout_micro_100", d
assert d["state"]["equity_usd"] == 95.0, d
' "$EXP" "$FIX_SENTINEL"

echo "PASS: demon-oi-breakout-hostctl.sh contract tests passed"
