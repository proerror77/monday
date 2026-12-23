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
grep -qx 'OnActiveSec=1m' "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-monitor.timer"
grep -qx 'OnUnitActiveSec=1m' "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-monitor.timer"
# Verify valid systemd OnCalendar syntax (exact form + systemd-analyze when present on Linux CI)
CAL_SPEC=$(awk -F= '/^OnCalendar=/{print $2}' "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-rebalance.timer")
[[ $CAL_SPEC == "*-*-* 00,04,08,12,16,20:05,15,25:00 UTC" ]]
if command -v systemd-analyze >/dev/null 2>&1; then
  systemd-analyze calendar "$CAL_SPEC" >/dev/null
fi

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
assert d["monitor_timer_enabled"] == "disabled", d
assert d["rebalance_timer"] == "inactive", d
assert d["rebalance_timer_enabled"] == "disabled", d
assert d["monitor_service"] == "inactive", d
assert d["rebalance_service"] == "inactive", d
' "$PAUSE_OUT"
grep -q '^stop xs-multi-alpha-live-small-rebalance.service xs-multi-alpha-live-small-monitor.service$' "${MOCK_STATE}/calls.log"

# 4b) Unreachable / always-failing systemctl MUST fail closed for BOTH pause (staged & unstaged) AND stage!
FAILING_SYSCTL="${TMP}/failing-systemctl"
cat > "$FAILING_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
echo "Failed to connect to bus: No such file or directory" >&2
exit 1
MOCK
chmod +x "$FAILING_SYSCTL"

if XS_TEST_SYSTEMCTL="$FAILING_SYSCTL" bash "$HOSTCTL" --test-root "$TEST_ROOT" pause >/dev/null 2>&1; then
  echo "FAIL: pause reported success when systemctl could not connect to bus (staged host)!" >&2
  exit 1
fi
UNSTAGED_ROOT="${TMP}/unstaged-root"
if XS_TEST_SYSTEMCTL="$FAILING_SYSCTL" bash "$HOSTCTL" --test-root "$UNSTAGED_ROOT" pause >/dev/null 2>&1; then
  echo "FAIL: pause reported success when systemctl could not connect to bus (unstaged host)!" >&2
  exit 1
fi
if XS_TEST_SYSTEMCTL="$FAILING_SYSCTL" bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "3333333333333333333333333333333333333333" >/dev/null 2>&1; then
  echo "FAIL: stage succeeded when systemctl could not verify stopped state!" >&2
  exit 1
fi
AFTER_FAIL_STAGE_SHA=$(shasum -a 256 "${TEST_ROOT}/opt/monday-xs-multi-alpha/RELEASE_INFO.json" | awk '{print $1}')
if [[ $ORIG_REL_SHA != "$AFTER_FAIL_STAGE_SHA" ]]; then
  echo "FAIL: stage mutated RELEASE_INFO.json after systemctl query failure!" >&2
  exit 1
fi

# 4c) Pause MUST also fail closed if stop/disable return 0 but is-active errors OR reports deactivating!
QUERY_ERR_SYSCTL="${TMP}/query-err-systemctl"
cat > "$QUERY_ERR_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
case "${1:-}" in
  disable|stop) exit 0 ;;
  is-active) echo "Failed to connect to bus" >&2; exit 1 ;;
  *) exit 1 ;;
esac
MOCK
chmod +x "$QUERY_ERR_SYSCTL"
if XS_TEST_SYSTEMCTL="$QUERY_ERR_SYSCTL" bash "$HOSTCTL" --test-root "$TEST_ROOT" pause >/dev/null 2>&1; then
  echo "FAIL: pause reported success when post-stop is-active query failed!" >&2
  exit 1
fi

DEACT_SYSCTL="${TMP}/deact-systemctl"
cat > "$DEACT_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
case "${1:-}" in
  disable|stop) exit 0 ;;
  is-active)
    if [[ ${2:-} == *rebalance.service ]]; then
      echo "deactivating"
      exit 3
    fi
    echo "inactive"
    exit 3
    ;;
  is-enabled) echo "disabled"; exit 1 ;;
  *) exit 0 ;;
esac
MOCK
chmod +x "$DEACT_SYSCTL"
if XS_TEST_SYSTEMCTL="$DEACT_SYSCTL" bash "$HOSTCTL" --test-root "$TEST_ROOT" pause >/dev/null 2>&1; then
  echo "FAIL: pause reported success while rebalance service was still deactivating!" >&2
  exit 1
fi

# 4d) Fresh-host stage MUST succeed cleanly on both systemd 255 (not-found rc=4) and older systemd (<249)
FRESH_255_SYSCTL="${TMP}/fresh-255-systemctl"
cat > "$FRESH_255_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
case "${1:-}" in
  daemon-reload) exit 0 ;;
  is-active) echo "inactive"; exit 4 ;;
  is-enabled) echo "not-found"; exit 4 ;;
  *) exit 0 ;;
esac
MOCK
chmod +x "$FRESH_255_SYSCTL"
XS_TEST_SYSTEMCTL="$FRESH_255_SYSCTL" bash "$HOSTCTL" --test-root "${TMP}/fresh255" stage "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT" >/dev/null

FRESH_OLD_SYSCTL="${TMP}/fresh-old-systemctl"
cat > "$FRESH_OLD_SYSCTL" <<'MOCK'
#!/usr/bin/env bash
ROOT_ETC="${XS_FRESH_OLD_SYSDIR:?}"
case "${1:-}" in
  daemon-reload) exit 0 ;;
  is-active) echo "inactive"; exit 3 ;;
  is-enabled)
    u="${2:?}"
    if [[ -e "${ROOT_ETC}/${u}" ]]; then
      echo "disabled"
      exit 1
    fi
    echo "Failed to get unit file state for ${u}: No such file or directory" >&2
    exit 1
    ;;
  *) exit 0 ;;
esac
MOCK
chmod +x "$FRESH_OLD_SYSCTL"
XS_TEST_SYSTEMCTL="$FRESH_OLD_SYSCTL" XS_FRESH_OLD_SYSDIR="${TMP}/freshold/etc/systemd/system" \
  bash "$HOSTCTL" --test-root "${TMP}/freshold" stage "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT" >/dev/null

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

# 8) Micro-10c profile staging: renders service units for main_b_micro_10c, rejects unsupported profile,
#    rejects tampered service unit mismatch, and exports main_b_micro_10c state cleanly!
if bash "$HOSTCTL" --test-root "${TMP}/badprof" stage --profile solo_carry7d "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT" >/dev/null 2>&1; then
  echo "FAIL: stage accepted unsupported LiveSmall profile solo_carry7d" >&2
  exit 1
fi

MICRO_ROOT="${TMP}/micro10c"
HOSTCTL_LINK="${TMP}/hostctl-symlink"
ln -s "$HOSTCTL" "$HOSTCTL_LINK"
MICRO_STAGE_OUT=$(XS_TEST_SYSTEMCTL="$FRESH_255_SYSCTL" \
  bash "$HOSTCTL_LINK" --test-root "$MICRO_ROOT" stage --profile main_b_micro_10c "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "xs_multi_alpha_staged", d
assert d["profile"] == "main_b_micro_10c", d
assert d["state_dir"].endswith("/main_b_micro_10c"), d
assert d["live_timers_enabled"] is False, d
' "$MICRO_STAGE_OUT"
grep -Eq '^ExecStart=.*--profile main_b_micro_10c --state-dir /var/lib/monday-xs-live-small/main_b_micro_10c ' \
  "${MICRO_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-rebalance.service"
grep -Eq '^ExecStart=.*--profile main_b_micro_10c --state-dir /var/lib/monday-xs-live-small/main_b_micro_10c ' \
  "${MICRO_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-monitor.service"

# Tampered service unit (mismatching RELEASE_INFO.json profile) MUST fail preflight closed!
cp "${REPO_ROOT}/deployment/aliyun/xs-multi-alpha-live-small-rebalance.service" \
  "${MICRO_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-rebalance.service"
mkdir -p "${MICRO_ROOT}/etc/monday-xs-live-small"
chmod 0750 "${MICRO_ROOT}/etc/monday-xs-live-small"
printf '%s=%s\n%s=%s\n%s=%s\n' \
  "$FIX_KEY_NAME" "fixture-api-id" \
  "$FIX_SEC_NAME" "$FIX_REDACT_SENTINEL" \
  "$FIX_HMAC_NAME" "$FIX_HMAC_VAL" > "${MICRO_ROOT}/etc/monday-xs-live-small/secrets.env"
chmod 0400 "${MICRO_ROOT}/etc/monday-xs-live-small/secrets.env"
PYTHONPATH="${REPO_ROOT}" PYTHONDONTWRITEBYTECODE=1 MONDAY_ENVELOPE_HMAC_KEY="$FIX_HMAC_VAL" \
  python3 -m python.xs_multi_alpha.envelope sign \
    --profile main_b_micro_10c \
    --account-id "uid-micro-test" \
    --max-nav-usd 150 --max-order-usd 18 --ttl-days 14 \
    --output "${MICRO_ROOT}/etc/monday-xs-live-small/envelope.json" >/dev/null
chmod 0440 "${MICRO_ROOT}/etc/monday-xs-live-small/envelope.json"
if bash "$HOSTCTL" --test-root "$MICRO_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted mismatched systemd service unit vs RELEASE_INFO.json!" >&2
  exit 1
fi

echo '{"mode":"live_small","profile":"main_b_micro_10c","equity_usd":87.04}' \
  > "${MICRO_ROOT}/var/lib/monday-xs-live-small/main_b_micro_10c/state.json"
MICRO_EXPORT=$(bash "$HOSTCTL" --test-root "$MICRO_ROOT" readonly-export)
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["profile"] == "main_b_micro_10c", d
assert d["state"]["equity_usd"] == 87.04, d
' "$MICRO_EXPORT"

# 9) Micro-10c 3x profile staging renders units for main_b_micro_10c_3x and exports state cleanly
MICRO3X_ROOT="${TMP}/micro10c3x"
MICRO3X_STAGE_OUT=$(XS_TEST_SYSTEMCTL="$FRESH_255_SYSCTL" \
  bash "$HOSTCTL_LINK" --test-root "$MICRO3X_ROOT" stage --profile main_b_micro_10c_3x "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "xs_multi_alpha_staged", d
assert d["profile"] == "main_b_micro_10c_3x", d
assert d["state_dir"].endswith("/main_b_micro_10c_3x"), d
' "$MICRO3X_STAGE_OUT"
grep -Eq '^ExecStart=.*--profile main_b_micro_10c_3x --state-dir /var/lib/monday-xs-live-small/main_b_micro_10c_3x ' \
  "${MICRO3X_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-rebalance.service"
echo '{"mode":"live_small","profile":"main_b_micro_10c_3x","equity_usd":86.82}' \
  > "${MICRO3X_ROOT}/var/lib/monday-xs-live-small/main_b_micro_10c_3x/state.json"
MICRO3X_EXPORT=$(bash "$HOSTCTL" --test-root "$MICRO3X_ROOT" readonly-export)
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["profile"] == "main_b_micro_10c_3x", d
assert d["state"]["equity_usd"] == 86.82, d
' "$MICRO3X_EXPORT"

# 10) Engine 3C full-market & unified dual-sleeve profiles
for FM_PROF in full_market_oi_mom_v1 full_market_oi_mom_micro_100 full_market_dual_sleeve_v1 full_market_dual_sleeve_micro_100; do
  FM_ROOT="${TMP}/${FM_PROF}"
  FM_STAGE_OUT=$(XS_TEST_SYSTEMCTL="$FRESH_255_SYSCTL" \
    bash "$HOSTCTL_LINK" --test-root "$FM_ROOT" stage --profile "$FM_PROF" "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
  python3 -c '
import json, sys
d = json.loads(sys.argv[1])
prof = sys.argv[2]
assert d["event"] == "xs_multi_alpha_staged", d
assert d["profile"] == prof, d
assert d["state_dir"].endswith("/" + prof), d
assert d["live_timers_enabled"] is False, d
' "$FM_STAGE_OUT" "$FM_PROF"
  grep -Eq "^ExecStart=.*--profile ${FM_PROF} --state-dir /var/lib/monday-xs-live-small/${FM_PROF} " \
    "${FM_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-rebalance.service"
  grep -Eq "^ExecStart=.*--profile ${FM_PROF} --state-dir /var/lib/monday-xs-live-small/${FM_PROF} " \
    "${FM_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-monitor.service"
  echo "{\"mode\":\"live_small\",\"profile\":\"${FM_PROF}\",\"equity_usd\":1800.0}" \
    > "${FM_ROOT}/var/lib/monday-xs-live-small/${FM_PROF}/state.json"
  FM_EXPORT=$(bash "$HOSTCTL" --test-root "$FM_ROOT" readonly-export)
  python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["profile"] == sys.argv[2], d
assert d["state"]["equity_usd"] == 1800.0, d
' "$FM_EXPORT" "$FM_PROF"
done

echo "PASS: xs-multi-alpha-hostctl.sh contract tests passed"
