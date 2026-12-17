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

# 1) Bad SHA-256 must fail closed
if bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" \
  "0000000000000000000000000000000000000000000000000000000000000000" "$DUMMY_COMMIT" >/dev/null 2>&1; then
  echo "FAIL: stage accepted mismatched tarball sha256" >&2
  exit 1
fi

# 2) Valid stage succeeds, installs units + RELEASE_INFO.json, keeps live_timers_enabled=false
STAGE_OUT=$(bash "$HOSTCTL" --test-root "$TEST_ROOT" stage "$TARBALL" "$TAR_SHA" "$DUMMY_COMMIT")
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["event"] == "xs_multi_alpha_staged", d
assert d["live_timers_enabled"] is False, d
assert d["git_commit"] == sys.argv[2], d
assert d["code_archive_sha256"] == sys.argv[3], d
' "$STAGE_OUT" "$DUMMY_COMMIT" "$TAR_SHA"

test -f "${TEST_ROOT}/opt/monday-xs-multi-alpha/RELEASE_INFO.json"
test -f "${TEST_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-rebalance.service"
test -f "${TEST_ROOT}/etc/systemd/system/xs-multi-alpha-live-small-monitor.timer"

# 3) Preflight fails closed on missing secrets, open permissions, symlinks, or unsafe shell syntax
ETC="${TEST_ROOT}/etc/monday-xs-live-small"
chmod 0750 "$ETC"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight passed without secrets.env" >&2
  exit 1
fi

cat > "${ETC}/secrets.env" <<'EOF'
BYBIT_API_KEY=demo-key-value
BYBIT_API_SECRET=super-secret-do-not-leak
MONDAY_ENVELOPE_HMAC_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
EOF
echo '{}' > "${ETC}/envelope.json"
chmod 0644 "${ETC}/secrets.env"
chmod 0440 "${ETC}/envelope.json"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted world-readable 0644 secrets.env" >&2
  exit 1
fi

# Unsafe shell injection marker inside secrets.env must NEVER execute!
MARKER="${TMP}/pwned_marker"
cat > "${ETC}/secrets.env" <<EOF
BYBIT_API_KEY=\$(touch ${MARKER})
BYBIT_API_SECRET=super-secret-do-not-leak
MONDAY_ENVELOPE_HMAC_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
EOF
chmod 0400 "${ETC}/secrets.env"
if bash "$HOSTCTL" --test-root "$TEST_ROOT" preflight >/dev/null 2>&1; then
  echo "FAIL: preflight accepted shell metacharacters in secrets.env" >&2
  exit 1
fi
if [[ -e $MARKER ]]; then
  echo "FAIL: secrets.env was shell-evaluated!" >&2
  exit 1
fi

# 4) Activate must fail closed without --confirm-activate
if bash "$HOSTCTL" --test-root "$TEST_ROOT" activate >/dev/null 2>&1; then
  echo "FAIL: activate succeeded without --confirm-activate" >&2
  exit 1
fi

# 5) readonly-export emits valid digests and NEVER leaks any secret from secrets.env
STATE_DIR="${TEST_ROOT}/var/lib/monday-xs-live-small/main_b_allweather_4f"
echo '{"mode":"live_small","equity_usd":2000.0}' > "${STATE_DIR}/state.json"
echo '{"event":"intraday_monitor","action":"ok"}' > "${STATE_DIR}/ledger.jsonl"
EXPORT_OUT=$(bash "$HOSTCTL" --test-root "$TEST_ROOT" readonly-export)
python3 -c '
import json, sys
raw = sys.argv[1]
assert "super-secret-do-not-leak" not in raw
assert "0123456789abcdef0123456789abcdef" not in raw
d = json.loads(raw)
assert d["releaseSha256"] and len(d["releaseSha256"]) == 64
assert d["stateSha256"] and len(d["stateSha256"]) == 64
assert d["ledgerSha256"] and len(d["ledgerSha256"]) == 64
assert d["state"]["equity_usd"] == 2000.0
assert len(d["ledgerEvents"]) == 1
' "$EXPORT_OUT"

echo "PASS: xs-multi-alpha-hostctl.sh contract tests passed"
