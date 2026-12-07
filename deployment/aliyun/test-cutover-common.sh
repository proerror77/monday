#!/usr/bin/env bash
# Unit and fail-closed contract tests for shared deployment/aliyun/*-lib.sh
# libraries: cutover-common-lib.sh, trading-ecs-common-lib.sh, and
# polymarket-raw-ops-common-lib.sh.
# shellcheck disable=SC1090,SC1091,SC2016,SC2030,SC2031,SC2034,SC2317,SC2329
set -euo pipefail

export LC_ALL=C
SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd -P)
readonly SCRIPT_DIR
readonly CUTOVER_LIB="$SCRIPT_DIR/cutover-common-lib.sh"
readonly TRADING_LIB="$SCRIPT_DIR/trading-ecs-common-lib.sh"
readonly POLYMARKET_LIB="$SCRIPT_DIR/polymarket-raw-ops-common-lib.sh"
readonly WORKFLOW="$SCRIPT_DIR/../../.github/workflows/acr-publish.yml"

if [[ -d /opt/homebrew/opt/coreutils/libexec/gnubin ]]; then
  export PATH="/opt/homebrew/opt/coreutils/libexec/gnubin:$PATH"
fi

for cmd in awk bash chmod cp grep id install jq ln mkdir mktemp mv readlink rm sed sha256sum shellcheck stat; do
  command -v "$cmd" >/dev/null 2>&1 || {
    printf 'missing cutover-common test dependency: %s\n' "$cmd" >&2
    exit 2
  }
done

# 1. Syntax & ShellCheck on all three shared libraries and this test.
bash -n "$CUTOVER_LIB" "$TRADING_LIB" "$POLYMARKET_LIB" "$0"
shellcheck "$CUTOVER_LIB" "$TRADING_LIB" "$POLYMARKET_LIB" "$0"

tmp_dir=$(mktemp -d)
tmp_dir=$(cd -- "$tmp_dir" && pwd -P)
trap 'chmod -R u+w "$tmp_dir" 2>/dev/null || true; rm -rf -- "$tmp_dir"' EXIT

assert_fails() {
  local label=$1
  shift
  if ("$@") >/dev/null 2>&1; then
    printf 'FAIL: expected failure for %s\n' "$label" >&2
    exit 1
  fi
}

# 2. Verify ACR publish workflow packages all three shared libraries.
grep -Fq 'trading-ecs-common-lib.sh' "$WORKFLOW"
grep -Fq 'polymarket-raw-ops-common-lib.sh' "$WORKFLOW"
grep -Fq 'cutover-common-lib.sh' "$WORKFLOW"

# 3. Verify fail-closed rejection when sibling shared libraries are absent or symlinked.
isolated="$tmp_dir/isolated"
empty_control="$tmp_dir/empty-control"
mkdir -p "$isolated" "$empty_control"
cp "$SCRIPT_DIR/trading-ecs-hostctl.sh" "$isolated/trading-ecs-hostctl.sh"
cp "$SCRIPT_DIR/trading-ecs-runtime.sh" "$isolated/trading-ecs-runtime.sh"
cp "$SCRIPT_DIR/polymarket-raw-ops-cutover.sh" "$isolated/polymarket-raw-ops-cutover.sh"
cp "$SCRIPT_DIR/polymarket-raw-ops-shadow-gate.sh" "$isolated/polymarket-raw-ops-shadow-gate.sh"
chmod 0755 "$isolated"/*.sh

assert_fails "trading-ecs-hostctl without lib" \
  env CONTROL_ROOT="$empty_control" bash "$isolated/trading-ecs-hostctl.sh"
assert_fails "trading-ecs-runtime without lib" \
  env CONTROL_ROOT="$empty_control" bash "$isolated/trading-ecs-runtime.sh"
assert_fails "polymarket-raw-ops-cutover without lib" \
  bash "$isolated/polymarket-raw-ops-cutover.sh"
assert_fails "polymarket-raw-ops-shadow-gate without lib" \
  bash "$isolated/polymarket-raw-ops-shadow-gate.sh"

# Symlinked sibling library must also be rejected fail-closed.
ln -s "$TRADING_LIB" "$isolated/trading-ecs-common-lib.sh"
ln -s "$POLYMARKET_LIB" "$isolated/polymarket-raw-ops-common-lib.sh"
assert_fails "trading-ecs-hostctl with symlinked lib" \
  env CONTROL_ROOT="$empty_control" bash "$isolated/trading-ecs-hostctl.sh"
assert_fails "polymarket-raw-ops-cutover with symlinked lib" \
  bash "$isolated/polymarket-raw-ops-cutover.sh"

# Confirm binance and bybit cutover scripts fail closed on missing/symlinked cutover-common-lib.sh.
for script in \
  "$SCRIPT_DIR/binance-usdm-reference-cutover.sh" \
  "$SCRIPT_DIR/host-bybit-options-cutover.sh"; do
  grep -Fq 'CUTOVER_COMMON_LIB="$SCRIPT_DIR/cutover-common-lib.sh"' "$script"
  grep -Fq 'if [[ ! -f $CUTOVER_COMMON_LIB || -L $CUTOVER_COMMON_LIB ]]; then' "$script"
done

# 4. Unit tests for cutover-common-lib.sh.
(
  source "$CUTOVER_LIB"
  CUTOVER_EXPECTED_UID=$(id -u)
  work="$tmp_dir/cutover-work"
  mkdir -p "$work"

  # cutover_sha256_file
  printf 'immutable payload\n' >"$work/payload.json"
  chmod 0640 "$work/payload.json"
  digest=$(cutover_sha256_file "$work/payload.json")
  [[ $digest =~ ^[a-f0-9]{64}$ ]]
  ln -s "$work/payload.json" "$work/payload.link"
  assert_fails "sha256 symlink" cutover_sha256_file "$work/payload.link"
  assert_fails "sha256 missing" cutover_sha256_file "$work/missing.json"

  # cutover_write_sha256_marker (PASSED.sha256 and FAILED.sha256)
  cutover_write_sha256_marker "$work" payload.json PASSED.sha256 0640
  [[ $(<"$work/PASSED.sha256") == "$digest  payload.json" ]]
  (cd "$work" && sha256sum --check --strict PASSED.sha256 >/dev/null)
  assert_fails "marker overwrite rejected" \
    cutover_write_sha256_marker "$work" payload.json PASSED.sha256 0640
  cutover_write_sha256_marker "$work" payload.json FAILED.sha256 0640
  [[ $(<"$work/FAILED.sha256") == "$digest  payload.json" ]]
  assert_fails "marker path traversal rejected" \
    cutover_write_sha256_marker "$work" ../payload.json OTHER.sha256 0640
  assert_fails "marker symlink target rejected" \
    cutover_write_sha256_marker "$work" payload.link LINK.sha256 0640

  # path_is_direct_or_absent
  path_is_direct_or_absent "$work/does-not-exist"
  path_is_direct_or_absent "$work"
  ln -s "$work" "$tmp_dir/work-link"
  assert_fails "symlink dir rejected" path_is_direct_or_absent "$tmp_dir/work-link"
  assert_fails "regular file rejected as dir" path_is_direct_or_absent "$work/payload.json"

  # secure_regular_file
  secure_regular_file "$work/payload.json"
  chmod 0660 "$work/payload.json"
  assert_fails "group-writable regular file rejected" secure_regular_file "$work/payload.json"
  chmod 0640 "$work/payload.json"
  assert_fails "symlink regular file rejected" secure_regular_file "$work/payload.link"

  # atomic_install & atomic_symlink
  printf 'v1\n' >"$work/src-v1"
  printf 'v2\n' >"$work/src-v2"
  atomic_install 0640 "$work/src-v1" "$work/dst"
  [[ $(<"$work/dst") == v1 ]]
  atomic_install 0640 "$work/src-v2" "$work/dst"
  [[ $(<"$work/dst") == v2 ]]
  ln -s /nonexistent "$work/dst.new.$$"
  assert_fails "atomic_install rejects pre-existing temp symlink" \
    atomic_install 0640 "$work/src-v1" "$work/dst"
  rm -f "$work/dst.new.$$"

  atomic_symlink "$work/src-v1" "$work/active-link"
  [[ $(readlink "$work/active-link") == "$work/src-v1" ]]
  atomic_symlink "$work/src-v2" "$work/active-link"
  [[ $(readlink "$work/active-link") == "$work/src-v2" ]]

  # cutover_require_env_value
  printf 'FOO=bar\n' >"$work/test.env"
  test_getter() { awk -F= -v k="$2" '$1 == k { c++; v=$2 } END { if (c != 1) exit 1; print v }' "$1"; }
  cutover_require_env_value test_getter "$work/test.env" FOO bar setting
  assert_fails "wrong env value" cutover_require_env_value test_getter "$work/test.env" FOO baz setting
  printf 'FOO=bar\n' >>"$work/test.env"
  assert_fails "duplicate env key" cutover_require_env_value test_getter "$work/test.env" FOO bar setting

  # cutover_require_empty_artifacts
  empty_lister() { :; }
  nonempty_lister() { printf '/spool/leftover.ndjson\n'; }
  cutover_require_empty_artifacts empty_lister
  assert_fails "non-empty artifacts" cutover_require_empty_artifacts nonempty_lister

  # cutover_verify_shadow_gate
  cand_sha=$(printf 'a%.0s' {1..64})
  bundle_sha=$(printf 'b%.0s' {1..64})
  src_rev=$(printf 'c%.0s' {1..40})
  gate_root="$work/gates"
  run_dir="$gate_root/$cand_sha/$bundle_sha/runs/run-1"
  ev_dir="$work/evidence"
  mkdir -p "$run_dir" "$ev_dir"
  jq -n --arg c "$cand_sha" --arg b "$bundle_sha" --arg s "$src_rev" \
    '{candidate_sha256:$c,deployment_bundle_sha256:$b,deployment_source_revision:$s,ok:true}' \
    >"$run_dir/gate.json"
  chmod 0640 "$run_dir/gate.json"
  cutover_write_sha256_marker "$run_dir" gate.json PASSED.sha256 0640
  cat >"$work/policy.jq" <<'JQ'
.candidate_sha256 == $candidate_sha256
and .deployment_bundle_sha256 == $deployment_bundle_sha256
and .deployment_source_revision == $deployment_source_revision
and .ok == true
JQ
  cutover_verify_shadow_gate "$gate_root" "$cand_sha" "$bundle_sha" "$src_rev" \
    "$work/policy.jq" "$ev_dir"
  [[ -f "$ev_dir/shadow-gate/gate.json" && -f "$ev_dir/shadow-gate/PASSED.sha256" ]]

  # Tampered gate.json must fail checksum verification.
  printf '\n' >>"$run_dir/gate.json"
  assert_fails "tampered gate.json" \
    cutover_verify_shadow_gate "$gate_root" "$cand_sha" "$bundle_sha" "$src_rev" \
    "$work/policy.jq" "$work/evidence-tampered"

  # Two PASSED markers must fail exact-one gate check.
  run_dir2="$gate_root/$cand_sha/$bundle_sha/runs/run-2"
  mkdir -p "$run_dir2"
  cp "$ev_dir/shadow-gate/gate.json" "$run_dir/gate.json"
  cp "$ev_dir/shadow-gate/gate.json" "$run_dir2/gate.json"
  chmod 0640 "$run_dir/gate.json" "$run_dir2/gate.json"
  cutover_write_sha256_marker "$run_dir2" gate.json PASSED.sha256 0640
  assert_fails "two passed gates" \
    cutover_verify_shadow_gate "$gate_root" "$cand_sha" "$bundle_sha" "$src_rev" \
    "$work/policy.jq" "$work/evidence-two"
)

# 5. Unit tests for trading-ecs-common-lib.sh.
(
  # Restore system PATH so stat matches uname -s on macOS and Linux alike.
  export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  source "$TRADING_LIB"
  EXPECTED_ROOT_UID=$(id -u)
  work="$tmp_dir/trading-work"
  mkdir -m 0750 "$work"
  [[ $(canonical_directory "$work") == "$work" ]]
  assert_fails "relative canonical_directory" canonical_directory "relative/dir"
  assert_fails "non-canonical .. directory" canonical_directory "$work/../trading-work"
  secure_directory "$work"

  valid_img="crpi-abc123-vpc.ap-northeast-1.personal.cr.aliyuncs.com/wildcard0923/hft-trading@sha256:$(printf 'd%.0s' {1..64})"
  valid_image_reference "$valid_img"
  [[ $(release_digest_hex "$valid_img") == "$(printf 'd%.0s' {1..64})" ]]
  [[ $(image_digest_hex "$valid_img") == "$(printf 'd%.0s' {1..64})" ]]
  assert_fails "tag image reference" valid_image_reference "${valid_img%@*}:latest"

  env_file="$work/current.env"
  cat >"$env_file" <<EOF
HFT_TRADING_IMAGE=$valid_img
HFT_RELEASE_MANIFEST_SHA256=$(printf 'e%.0s' {1..64})
HFT_ACTIVATION_DIR=$work
HFT_ACTIVATION_SHA256=$(printf 'f%.0s' {1..64})
HFT_SOURCE_REVISION=$(printf '1%.0s' {1..40})
EOF
  chmod 0600 "$env_file"
  trading_ecs_load_current_env "$env_file"
  [[ $HFT_TRADING_IMAGE == "$valid_img" ]]
  chmod 0644 "$env_file"
  assert_fails "world-readable current.env" trading_ecs_load_current_env "$env_file"
)

# 6. Unit tests for polymarket-raw-ops-common-lib.sh.
(
  source "$POLYMARKET_LIB"
  valid_absolute_path /opt/monday/control/polymarket-raw-ops
  assert_fails "relative path" valid_absolute_path opt/monday
  assert_fails "double slash" valid_absolute_path /opt//monday
  assert_fails "parent traversal" valid_absolute_path /opt/../etc
  assert_fails "trailing dotdot" valid_absolute_path /opt/..

  assets=$(release_control_assets "$SCRIPT_DIR")
  grep -Fxq 'polymarket-raw-ops-common-lib.sh' <<<"$assets"
  grep -Fxq 'polymarket-raw-ops-shadow-gate.sh' <<<"$assets"
  grep -Fxq 'polymarket-raw-ops-cutover.sh' <<<"$assets"

  # env_value and oss_config_sha256
  die() { printf '%s\n' "$*" >&2; exit 1; }
  oss_env="$tmp_dir/oss.env"
  cat >"$oss_env" <<'EOF'
OSS_BUCKET=monday-lob-apne1-1045353359
OSS_ENDPOINT=oss-ap-northeast-1-internal.aliyuncs.com
OSS_REGION=ap-northeast-1
ALIYUN_PROFILE=ecs-role
ZSTD_TIMEOUT_SECONDS=120
OSS_COPY_TIMEOUT_SECONDS=300
EOF
  [[ $(env_value OSS_REGION "$oss_env") == ap-northeast-1 ]]
  oss_hash=$(oss_config_sha256 "$oss_env")
  [[ $oss_hash =~ ^[a-f0-9]{64}$ ]]
  printf 'OSS_REGION=dup\n' >>"$oss_env"
  assert_fails "duplicate env_value key" env_value OSS_REGION "$oss_env"
)

printf 'Cutover common shared library tests passed\n'
