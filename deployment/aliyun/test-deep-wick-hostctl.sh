#!/usr/bin/env bash
# Contract tests for deployment/aliyun/deep-wick-hostctl.sh (runs strictly under --test-root).

set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
HOSTCTL="${REPO_ROOT}/deployment/aliyun/deep-wick-hostctl.sh"
TEST_TMP=$(mktemp -d)
trap 'rm -rf "$TEST_TMP"' EXIT

chmod +x "$HOSTCTL"

# Locate or build the native Rust monday-deep-wick-live binary
BIN_PATH="${DW_TEST_BINARY:-}"
if [[ -z $BIN_PATH ]]; then
  if [[ -x "${REPO_ROOT}/rust_hft/target/debug/monday-deep-wick-live" ]]; then
    BIN_PATH="${REPO_ROOT}/rust_hft/target/debug/monday-deep-wick-live"
  elif [[ -x "${REPO_ROOT}/rust_hft/target/release/monday-deep-wick-live" ]]; then
    BIN_PATH="${REPO_ROOT}/rust_hft/target/release/monday-deep-wick-live"
  else
    cargo build --manifest-path "${REPO_ROOT}/rust_hft/Cargo.toml" -p hft-deep-wick-live --bin monday-deep-wick-live --locked >&2
    BIN_PATH="${REPO_ROOT}/rust_hft/target/debug/monday-deep-wick-live"
  fi
fi

# Create release tarball containing bin/monday-deep-wick-live
TAR_SRC="${TEST_TMP}/rel-src"
mkdir -p "${TAR_SRC}/bin"
cp "$BIN_PATH" "${TAR_SRC}/bin/monday-deep-wick-live"
chmod 0750 "${TAR_SRC}/bin/monday-deep-wick-live"
TAR="${TEST_TMP}/deep-wick-rel.tar.gz"
tar -C "$TAR_SRC" -czf "$TAR" bin/monday-deep-wick-live
if command -v sha256sum >/dev/null 2>&1; then
  TAR_SHA=$(sha256sum "$TAR" | awk '{print $1}')
else
  TAR_SHA=$(shasum -a 256 "$TAR" | awk '{print $1}')
fi
COMMIT_SHA=$(git -C "$REPO_ROOT" rev-parse HEAD)

# Fake systemctl harness
FAKE_SYSCTL="${TEST_TMP}/fake-systemctl"
STATE_FILE="${TEST_TMP}/svc-state"
printf 'inactive\ndisabled\n' > "$STATE_FILE"
cat > "$FAKE_SYSCTL" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
SF="${DW_FAKE_STATE_FILE}"
act=$(sed -n '1p' "$SF")
ena=$(sed -n '2p' "$SF")
case "${1:-}" in
  daemon-reload) exit 0 ;;
  is-active)
    echo "$act"
    [[ $act == active ]] && exit 0 || exit 3
    ;;
  is-enabled)
    echo "$ena"
    [[ $ena == enabled ]] && exit 0 || exit 1
    ;;
  enable)
    printf 'active\nenabled\n' > "$SF"
    exit 0
    ;;
  disable)
    printf 'inactive\ndisabled\n' > "$SF"
    exit 0
    ;;
  *) exit 0 ;;
esac
EOF
chmod +x "$FAKE_SYSCTL"
export DW_FAKE_STATE_FILE="$STATE_FILE"
export DW_TEST_SYSTEMCTL="$FAKE_SYSCTL"

ROOT1="${TEST_TMP}/root1"
mkdir -p "$ROOT1"

# 1. Symlink invocation must resolve SCRIPT_DIR cleanly and stage deep_wick_180_micro
SYMLINK_CTL="${TEST_TMP}/deep-wick-hostctl-link"
ln -s "$HOSTCTL" "$SYMLINK_CTL"
out_stage=$("$SYMLINK_CTL" --test-root "$ROOT1" stage --profile deep_wick_180_micro "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_stage" | grep -q '"event": "deep_wick_staged"'
echo "$out_stage" | grep -q '"profile": "deep_wick_180_micro"'
grep -q -- '--profile deep_wick_180_micro --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_micro' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"
grep -q -- '^ReadWritePaths=/var/lib/monday-deep-wick-live-small/deep_wick_180_micro$' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"
grep -q -- '^TimeoutStopSec=120s$' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"

# 2. Stage must reject bad SHA-256
if "$HOSTCTL" --test-root "$ROOT1" stage "$TAR" "0000000000000000000000000000000000000000000000000000000000000000" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected bad SHA-256 rejection" >&2
  exit 1
fi

# 3. Stage must reject while service is active
printf 'active\nenabled\n' > "$STATE_FILE"
if "$HOSTCTL" --test-root "$ROOT1" stage "$TAR" "$TAR_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection while service active" >&2
  exit 1
fi

# 4. Pause must stop and disable service cleanly
out_pause=$("$HOSTCTL" --test-root "$ROOT1" pause)
echo "$out_pause" | grep -q '"service_state": "inactive"'
echo "$out_pause" | grep -q '"service_enabled": "disabled"'

# 5. Stage deep_wick_200_micro renders profile-bound service unit
out_stage2=$("$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_200_micro "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_stage2" | grep -q '"profile": "deep_wick_200_micro"'
grep -q -- '--profile deep_wick_200_micro --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_200_micro' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"

# 6. Preflight rejects insecure secrets.env permissions (0644) and quoted shell values
ETC="${ROOT1}/etc/monday-deep-wick-live-small"
mkdir -p "$ETC"
chmod 0750 "$ETC"
printf 'BYBIT_API_KEY=k\nBYBIT_API_SECRET=s\nMONDAY_ENVELOPE_HMAC_KEY=h\n' > "${ETC}/secrets.env"
printf '{}\n' > "${ETC}/envelope.json"
chmod 0644 "${ETC}/secrets.env"
chmod 0440 "${ETC}/envelope.json"
if "$HOSTCTL" --test-root "$ROOT1" preflight 2>/dev/null; then
  echo "FAIL: expected preflight rejection on 0644 secrets.env" >&2
  exit 1
fi
chmod 0400 "${ETC}/secrets.env"
chmod 0600 "${ETC}/envelope.json"
if "$HOSTCTL" --test-root "$ROOT1" preflight 2>/dev/null; then
  echo "FAIL: expected preflight rejection on 0600 envelope.json" >&2
  exit 1
fi

# 7. Activate and flatten require explicit confirmation flags
if "$HOSTCTL" --test-root "$ROOT1" activate 2>/dev/null; then
  echo "FAIL: expected activate rejection without --confirm-activate" >&2
  exit 1
fi
if "$HOSTCTL" --test-root "$ROOT1" flatten 2>/dev/null; then
  echo "FAIL: expected flatten rejection without --confirm-flatten" >&2
  exit 1
fi

# 8. readonly-export never reads secrets and refuses symlinks inside state_dir
SECRET_VICTIM="${TEST_TMP}/secret-victim.json"
printf '{"secret":"MUST_NOT_LEAK"}\n' > "$SECRET_VICTIM"
ln -s "$SECRET_VICTIM" "${ROOT1}/var/lib/monday-deep-wick-live-small/deep_wick_200_micro/status.json"
exp_out=$("$HOSTCTL" --test-root "$ROOT1" readonly-export)
echo "$exp_out" | grep -q '"profile": "deep_wick_200_micro"'
echo "$exp_out" | grep -q '"status": null'
if echo "$exp_out" | grep -q 'BYBIT_API_KEY\|MUST_NOT_LEAK'; then
  echo "FAIL: readonly-export leaked secrets or followed symlink" >&2
  exit 1
fi
rm -f "${ROOT1}/var/lib/monday-deep-wick-live-small/deep_wick_200_micro/status.json"

# 9. stage refuses symlinked state directory
ROOT_SYM="${TEST_TMP}/root-sym"
mkdir -p "${ROOT_SYM}/var/lib/monday-deep-wick-live-small"
ln -s "$TEST_TMP" "${ROOT_SYM}/var/lib/monday-deep-wick-live-small/deep_wick_180_micro"
if "$HOSTCTL" --test-root "$ROOT_SYM" stage --profile deep_wick_180_micro "$TAR" "$TAR_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection on symlinked state_dir" >&2
  exit 1
fi

# 10. stage refuses tarballs containing symlink members
BAD_TAR_DIR="${TEST_TMP}/bad-tar-src"
mkdir -p "${BAD_TAR_DIR}/bin"
ln -s /etc/passwd "${BAD_TAR_DIR}/bin/monday-deep-wick-live"
BAD_TAR="${TEST_TMP}/bad-rel.tar.gz"
tar -C "$BAD_TAR_DIR" -czf "$BAD_TAR" bin/monday-deep-wick-live
if command -v sha256sum >/dev/null 2>&1; then
  BAD_SHA=$(sha256sum "$BAD_TAR" | awk '{print $1}')
else
  BAD_SHA=$(shasum -a 256 "$BAD_TAR" | awk '{print $1}')
fi
ROOT_BADTAR="${TEST_TMP}/root-badtar"
mkdir -p "$ROOT_BADTAR"
if "$HOSTCTL" --test-root "$ROOT_BADTAR" stage --profile deep_wick_180_micro "$BAD_TAR" "$BAD_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection on tarball with symlink member" >&2
  exit 1
fi

# 11. stage installs needrestart override when etc/needrestart/conf.d exists
ROOT_NR="${TEST_TMP}/root-nr"
mkdir -p "${ROOT_NR}/etc/needrestart/conf.d"
out_nr=$("$HOSTCTL" --test-root "$ROOT_NR" stage --profile deep_wick_180_micro "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_nr" | grep -q '"needrestart_override_installed": true'
grep -q 'deep-wick-live-small' "${ROOT_NR}/etc/needrestart/conf.d/90-monday-deep-wick-live-small.conf"

# 12. stage refuses symlinked needrestart conf.d fail-closed
ROOT_NRSYM="${TEST_TMP}/root-nrsym"
NR_VICTIM="${TEST_TMP}/nr-victim"
mkdir -p "${ROOT_NRSYM}/etc/needrestart" "$NR_VICTIM"
ln -s "$NR_VICTIM" "${ROOT_NRSYM}/etc/needrestart/conf.d"
if "$HOSTCTL" --test-root "$ROOT_NRSYM" stage --profile deep_wick_180_micro "$TAR" "$TAR_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection on symlinked needrestart/conf.d" >&2
  exit 1
fi
if [[ -e "${NR_VICTIM}/90-monday-deep-wick-live-small.conf" ]]; then
  echo "FAIL: wrote through symlinked needrestart/conf.d" >&2
  exit 1
fi

# 13. stage supports stepped scaling profiles deep_wick_180_3x, deep_wick_180_3x_lev, and deep_wick_180_5x
out_stage3x=$("$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_180_3x "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_stage3x" | grep -q '"profile": "deep_wick_180_3x"'
grep -q -- '--profile deep_wick_180_3x --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_3x' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"
out_stage3xlev=$("$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_180_3x_lev "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_stage3xlev" | grep -q '"profile": "deep_wick_180_3x_lev"'
grep -q -- '--profile deep_wick_180_3x_lev --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_3x_lev' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"
out_stage5x=$("$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_180_5x "$TAR" "$TAR_SHA" "$COMMIT_SHA")
echo "$out_stage5x" | grep -q '"profile": "deep_wick_180_5x"'
grep -q -- '--profile deep_wick_180_5x --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_5x' "${ROOT1}/etc/systemd/system/deep-wick-live-small.service"

# 14. GBDT v2 profiles fail closed when model JSON is absent or SHA-256 mismatched
if "$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_gbdt_v2_p2_100 "$TAR" "$TAR_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection for GBDT v2 profile without models/strategy_b_gbdt_v2.json" >&2
  exit 1
fi
BAD_GBDT_DIR="${TEST_TMP}/bad-gbdt-src"
mkdir -p "${BAD_GBDT_DIR}/bin" "${BAD_GBDT_DIR}/models"
cp "$BIN_PATH" "${BAD_GBDT_DIR}/bin/monday-deep-wick-live"
printf '{"tampered":true}\n' > "${BAD_GBDT_DIR}/models/strategy_b_gbdt_v2.json"
BAD_GBDT_TAR="${TEST_TMP}/bad-gbdt-rel.tar.gz"
tar -C "$BAD_GBDT_DIR" -czf "$BAD_GBDT_TAR" bin/monday-deep-wick-live models/strategy_b_gbdt_v2.json
if command -v sha256sum >/dev/null 2>&1; then
  BAD_GBDT_SHA=$(sha256sum "$BAD_GBDT_TAR" | awk '{print $1}')
else
  BAD_GBDT_SHA=$(shasum -a 256 "$BAD_GBDT_TAR" | awk '{print $1}')
fi
if "$HOSTCTL" --test-root "$ROOT1" stage --profile deep_wick_gbdt_v2_p6_100 "$BAD_GBDT_TAR" "$BAD_GBDT_SHA" "$COMMIT_SHA" 2>/dev/null; then
  echo "FAIL: expected stage rejection for GBDT v2 profile with mismatched model SHA-256" >&2
  exit 1
fi

echo "PASS: all deep-wick-hostctl contract tests passed"
