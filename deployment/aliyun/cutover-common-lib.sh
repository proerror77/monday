#!/usr/bin/env bash
# Shared fail-closed operational primitives for collector host cutover scripts.
# Sourced by binance-usdm-reference-cutover.sh and host-bybit-options-cutover.sh.

cutover_sha256_file() {
  local path=$1
  [[ -f $path && ! -L $path ]] || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "$path" | awk '{print $1}'
  elif command -v gsha256sum >/dev/null 2>&1; then
    gsha256sum -- "$path" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -- "$path" | awk '{print $1}'
  else
    return 127
  fi
}

cutover_require_commands() {
  local cmd
  for cmd in "$@"; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
      printf 'missing required command: %s\n' "$cmd" >&2
      exit 2
    fi
  done
}

path_is_direct_or_absent() {
  local path=$1 resolved
  [[ -e $path || -L $path ]] || return 0
  [[ -d $path && ! -L $path ]] || return 1
  resolved=$(readlink -f -- "$path") || return 1
  [[ $resolved == "$path" ]]
}

cutover_prepare_evidence_roots() {
  local root_dir=$1
  local path
  for path in /data/monday /data/monday/evidence "$root_dir"; do
    if ! path_is_direct_or_absent "$path"; then
      printf 'evidence path contains a symlink: %s\n' "$path" >&2
      exit 1
    fi
  done
  install -d -m 0750 "$root_dir"
}

cutover_create_evidence_dir() {
  local target_dir=$1
  mkdir -m 0750 -- "$target_dir" \
    || { printf 'refusing to reuse cutover evidence directory: %s\n' "$target_dir" >&2; exit 1; }
}

fail() {
  FAILURE_REASON=$*
  printf '%s\n' "$FAILURE_REASON" >&2
  exit 1
}

secure_regular_file() {
  local path=$1 mode owner expected_uid=${CUTOVER_EXPECTED_UID:-0}
  [[ -f $path && ! -L $path ]] || fail "required regular file is missing or a symlink: $path"
  owner=$(stat -c %u -- "$path")
  mode=$(stat -c %a -- "$path")
  [[ $owner == "$expected_uid" ]] || fail "required file is not root-owned: $path"
  (( (8#$mode & 022) == 0 )) || fail "required file is group/world writable: $path"
}

cutover_require_env_value() {
  local getter=$1 file=$2 key=$3 expected=$4 label=${5:-setting} actual
  if ! actual=$("$getter" "$file" "$key"); then
    fail "$file must contain exactly one $key $label"
  fi
  [[ $actual == "$expected" ]] || fail "$file has unsafe $key=$actual (expected $expected)"
}

atomic_install() {
  local mode=$1 source=$2 destination=$3 temporary
  temporary="${destination}.new.$$"
  [[ ! -e $temporary && ! -L $temporary ]] || return 1
  install -m "$mode" "$source" "$temporary" || return 1
  mv -Tf "$temporary" "$destination" || return 1
}

atomic_symlink() {
  local target=$1 link=$2 temporary
  temporary="${link}.symlink.$$"
  [[ ! -e $temporary && ! -L $temporary ]] || return 1
  ln -s "$target" "$temporary" || return 1
  mv -Tf "$temporary" "$link" || return 1
}

canonical_spool_paths_safe() {
  local path
  for path in /data/monday /data/monday/spool "$CANONICAL_SPOOL"; do
    path_is_direct_or_absent "$path" || return 1
  done
}

cutover_require_empty_artifacts() {
  local lister=$1 remaining
  remaining=$("$lister") || return 1
  if [[ -n $remaining ]]; then
    printf '%s\n' "$remaining" >&2
    return 1
  fi
}

cutover_copy_regular_evidence() {
  local source=$1 destination=$2
  if [[ -f $source && ! -L $source ]]; then
    install -m 0640 "$source" "$destination"
  fi
}

# Publish an immutable single-entry SHA-256 receipt marker (e.g. PASSED.sha256 or
# FAILED.sha256) using noclobber so existing markers are never overwritten.
cutover_write_sha256_marker() {
  local directory=$1 target_file=$2 marker_name=$3 mode=${4:-0640}
  local target_path="$directory/$target_file" marker_path="$directory/$marker_name" digest
  [[ -d $directory && ! -L $directory ]] || return 1
  [[ $target_file != */* && $marker_name != */* ]] || return 1
  [[ -f $target_path && ! -L $target_path ]] || return 1
  [[ ! -e $marker_path && ! -L $marker_path ]] || return 1
  digest=$(cutover_sha256_file "$target_path") || return 1
  [[ $digest =~ ^[a-f0-9]{64}$ ]] || return 1
  (set -C; printf '%s  %s\n' "$digest" "$target_file" >"$marker_path") || return 1
  chmod "$mode" "$marker_path" || return 1
}

# Validate one immutable passed shadow gate bundle against its jq policy and
# archive gate.json + PASSED.sha256 into <evidence_dir>/shadow-gate/.
# Extra arguments after evidence_dir are passed directly to jq before -f.
cutover_verify_shadow_gate() {
  local gate_root=$1 candidate_sha=$2 bundle_sha=$3 source_revision=$4
  local gate_policy=$5 target_dir=$6
  shift 6
  local gate_bundle_dir gate_marker gate_dir gate_json path marker_entry
  local -a gate_markers=()
  gate_bundle_dir="$gate_root/$candidate_sha/$bundle_sha"
  for path in "$gate_root" "$gate_root/$candidate_sha" "$gate_bundle_dir" \
    "$gate_bundle_dir/runs"; do
    path_is_direct_or_absent "$path" || fail "shadow gate path contains a symlink: $path"
  done
  shopt -s nullglob
  gate_markers=("$gate_bundle_dir"/runs/*/PASSED.sha256)
  shopt -u nullglob
  (( ${#gate_markers[@]} == 1 )) \
    || fail "expected exactly one immutable passed shadow gate, found ${#gate_markers[@]}"
  gate_marker=${gate_markers[0]}
  gate_dir=${gate_marker%/*}
  gate_json="$gate_dir/gate.json"
  path_is_direct_or_absent "$gate_dir" \
    || fail "shadow gate run path contains a symlink: $gate_dir"
  secure_regular_file "$gate_json"
  secure_regular_file "$gate_marker"
  [[ $(wc -l < "$gate_marker") -eq 1 ]] || fail 'PASSED.sha256 must contain exactly one entry'
  marker_entry=$(<"$gate_marker")
  [[ $marker_entry =~ ^[A-Fa-f0-9]{64}[[:space:]]+gate\.json$ ]] \
    || fail 'PASSED.sha256 must contain only the gate.json SHA-256 entry'
  (cd "$gate_dir" && sha256sum --check --strict PASSED.sha256) \
    || fail 'PASSED.sha256 digest verification failed'
  jq -e \
    --arg candidate_sha256 "$candidate_sha" \
    --arg deployment_bundle_sha256 "$bundle_sha" \
    --arg deployment_source_revision "$source_revision" \
    "$@" \
    -f "$gate_policy" "$gate_json" >/dev/null \
    || fail 'candidate shadow gate does not meet production thresholds'
  install -d -m 0750 "$target_dir/shadow-gate" || fail 'could not create shadow-gate evidence directory'
  install -m 0640 "$gate_json" "$target_dir/shadow-gate/gate.json" || fail 'could not archive gate.json'
  install -m 0640 "$gate_marker" "$target_dir/shadow-gate/PASSED.sha256" || fail 'could not archive PASSED.sha256'
}

on_error() {
  local rc=$?
  if [[ -z ${FAILURE_REASON:-} ]]; then
    FAILURE_REASON="command failed with exit $rc during $STEP: $BASH_COMMAND"
  fi
}

cutover_on_exit() {
  local rc=$?
  trap - EXIT ERR
  set +e
  if (( SUCCESS == 0 )); then
    # shellcheck disable=SC2034 # Read by caller's write_evidence().
    RESULT=failed
    if (( TRANSITION_STARTED )); then
      if [[ ${OPERATION:-} == resume-rollback ]]; then
        systemctl disable --now "${TRANSITION_MASK_UNITS[@]}" >/dev/null 2>&1 || true
        # shellcheck disable=SC2034 # Read by caller's write_evidence().
        mask_transition_units || ROLLBACK_RESULT=resume-containment-failed
      else
        rollback_after_failure
      fi
    fi
    if write_evidence; then
      printf 'cutover failed; evidence: %s/cutover.json\n' "$EVIDENCE_DIR" >&2
    else
      printf 'cutover failed and evidence could not be written under %s\n' "$EVIDENCE_DIR" >&2
    fi
  fi
  exit "$rc"
}
