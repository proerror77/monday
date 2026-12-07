#!/usr/bin/env bash
# Shared fail-closed release-control, path-trust, journal, and preflight
# primitives for polymarket-raw-ops-cutover.sh and polymarket-raw-ops-shadow-gate.sh.

readonly -a BASELINE_UNIT_ASSETS=(
  polymarket-reference-collector.service
  polymarket-reference-upload.service
  polymarket-reference-upload.timer
  polymarket-market-tape-upload.service
  polymarket-market-tape-upload.timer
)

# shellcheck disable=SC2034 # Consumed by sourcing cutover/shadow-gate scripts.
readonly -a UNIT_ASSETS=(
  polymarket-reference-collector.service
  polymarket-reference-upload.service
  polymarket-reference-upload.timer
  polymarket-market-tape-upload.service
  polymarket-market-tape-upload.timer
  polymarket-market-tape-upload-watchdog.service
  polymarket-market-tape-upload-watchdog.timer
)

polymarket_require_root_regular_file() {
  local path=$1 label=$2 missing_prefix=$3 owner mode
  [[ -f $path && ! -L $path ]] || die "${missing_prefix}: $path"
  owner=$(stat -c %u -- "$path")
  mode=$(stat -c %a -- "$path")
  [[ $owner == 0 ]] || die "${label} file is not root-owned: $path"
  (( (8#$mode & 022) == 0 )) \
    || die "${label} file is group/world writable: $path"
}

polymarket_verify_file() {
  local verifier=${POLYMARKET_FILE_VERIFIER:-}
  if [[ -z $verifier ]]; then
    if declare -F secure_regular_file >/dev/null 2>&1; then
      verifier=secure_regular_file
    else
      verifier=secure_control_file
    fi
  fi
  "$verifier" "$1"
}

bundle_sha256() {
  local directory=${1:-$SCRIPT_DIR}
  (
    cd "$directory" || exit 1
    sha256sum "${BUNDLE_ASSETS[@]}" | sha256sum | awk '{print $1}'
  )
}

release_control_assets() {
  local control_dir=$1 gate=$1/polymarket-raw-ops-shadow-gate.sh
  [[ -f $gate && ! -L $gate ]] || return 1
  awk '
    $0 == "readonly -a BUNDLE_ASSETS=(" {
      if (found || inside) exit 2
      found = 1
      inside = 1
      next
    }
    inside && $0 == ")" {
      inside = 0
      closed = 1
      next
    }
    inside {
      if ($0 !~ /^  [A-Za-z0-9@._][A-Za-z0-9@._-]*$/) exit 2
      sub(/^  /, "")
      if ($0 == "." || $0 == ".." || seen[$0]++) exit 2
      if ($0 == "polymarket-raw-ops-shadow-gate.sh") has_gate = 1
      print
      count += 1
    }
    END {
      if (!found || !closed || inside || count == 0 || !has_gate) exit 2
    }
  ' "$gate"
}

direct_directory() {
  local path=$1
  [[ -d $path && ! -L $path && $(readlink -f -- "$path") == "$path" ]]
}

secure_root_directory() {
  local path=$1 owner mode
  direct_directory "$path" || return 1
  owner=$(stat -c %u -- "$path") || return 1
  mode=$(stat -c %a -- "$path") || return 1
  [[ $owner == 0 ]] && (( (8#$mode & 0022) == 0 ))
}

valid_absolute_path() {
  local path=$1
  [[ $path == /* && $path != *//* && $path != */./* && $path != */../* \
    && $path != */. && $path != */.. ]]
}

secure_root_chain() {
  local path=$1 remainder component current=
  valid_absolute_path "$path" || return 1
  if [[ $path == / ]]; then
    secure_root_directory /
    return
  fi
  remainder=${path#/}
  while [[ -n $remainder ]]; do
    component=${remainder%%/*}
    [[ -n $component ]] || return 1
    current="$current/$component"
    secure_root_directory "$current" || return 1
    [[ $remainder == "$component" ]] && break
    remainder=${remainder#*/}
  done
}

secure_root_chain_or_absent() {
  local path=$1 ancestor=$1 parent
  valid_absolute_path "$path" || return 1
  [[ ! -L $path ]] || return 1
  if [[ -e $path ]]; then
    secure_root_chain "$path"
    return
  fi
  while [[ ! -e $ancestor && ! -L $ancestor ]]; do
    parent=${ancestor%/*}
    [[ -n $parent ]] || parent=/
    [[ $parent != "$ancestor" ]] || return 1
    ancestor=$parent
  done
  [[ ! -L $ancestor ]] || return 1
  secure_root_chain "$ancestor"
}

secure_collector_directory() {
  local path=$1 owner group mode parent
  direct_directory "$path" || return 1
  owner=$(stat -c %U -- "$path") || return 1
  group=$(stat -c %G -- "$path") || return 1
  mode=$(stat -c %a -- "$path") || return 1
  [[ $owner == hftcollector && $group == hftcollector && $mode == 750 ]] || return 1
  parent=${path%/*}
  secure_root_chain "$parent"
}

verify_legacy_state_handoff_preflight() {
  local baseline_mode=$1 state_path=$2 parent owner group mode
  [[ $baseline_mode == legacy_python || $baseline_mode == rust_release \
    || $baseline_mode == rust_bootstrap ]] || return 1
  [[ $baseline_mode == legacy_python ]] || return 0
  parent=${state_path%/*}
  secure_collector_directory "$parent" || return 1
  [[ -f $state_path && ! -L $state_path ]] || return 1
  owner=$(stat -c %U -- "$state_path") || return 1
  group=$(stat -c %G -- "$state_path") || return 1
  mode=$(stat -c %a -- "$state_path") || return 1
  [[ $owner == hftcollector && $group == hftcollector && $mode == 640 ]] || return 1
  jq -e '
    type == "object"
    and (.markets | type == "object")
    and all(.markets[]; type == "object")
    and (.trade_seen | type == "object")
    and all(.trade_seen[];
      type == "object"
      and all(.[]; type == "number" and floor == .))
  ' "$state_path" >/dev/null 2>&1
}

secure_release_directory() {
  local path=$1 owner mode
  secure_root_chain "$path" || return 1
  owner=$(stat -c %u -- "$path") || return 1
  mode=$(stat -c %a -- "$path") || return 1
  [[ $owner == 0 && $mode == 755 ]]
}

verify_release_manifest() {
  local manifest=$1
  polymarket_verify_file "$manifest" || return 1
  jq -e -s --arg schema "$RELEASE_MANIFEST_SCHEMA" '
    length == 1 and (.[0] |
      .schema == $schema
      and (keys | sort) == (["candidate","control_archive","control_manifest",
        "schema","source_revision"] | sort)
      and (.source_revision | type == "string" and test("^[a-f0-9]{40,64}$"))
      and .candidate.file == "polymarket-raw-ops"
      and (.candidate | keys | sort) == ["file","sha256"]
      and (.candidate.sha256 | type == "string" and test("^[a-f0-9]{64}$"))
      and .control_manifest.file == "polymarket-raw-ops-control-assets.sha256"
      and (.control_manifest | keys | sort) == ["file","sha256"]
      and (.control_manifest.sha256 | type == "string" and test("^[a-f0-9]{64}$"))
      and .control_archive.file == "polymarket-raw-ops-control.tar.gz"
      and (.control_archive | keys | sort) == ["file","sha256"]
      and (.control_archive.sha256 | type == "string" and test("^[a-f0-9]{64}$"))
    )
  ' "$manifest" >/dev/null
}

verify_release_binding() {
  local manifest=$1 expected_manifest_sha=$2 expected_candidate_sha=$3
  local expected_source_revision=$4 expected_bundle_sha=$5 expected_archive_sha=$6
  local candidate=$7 control_dir=${8:-$SCRIPT_DIR}
  verify_release_manifest "$manifest" || return 1
  [[ $(sha256sum "$manifest" | awk '{print $1}') == "$expected_manifest_sha" ]] \
    || return 1
  [[ $(jq -er -s '.[0].candidate.sha256' "$manifest") \
    == "$expected_candidate_sha" ]] || return 1
  [[ $(jq -er -s '.[0].source_revision' "$manifest") \
    == "$expected_source_revision" ]] || return 1
  [[ $(jq -er -s '.[0].control_manifest.sha256' "$manifest") \
    == "$expected_bundle_sha" ]] || return 1
  [[ $(jq -er -s '.[0].control_archive.sha256' "$manifest") \
    == "$expected_archive_sha" ]] || return 1
  [[ $(bundle_sha256 "$control_dir") == "$expected_bundle_sha" ]] || return 1
  printf '%s  %s\n' "$expected_candidate_sha" "$candidate" \
    | sha256sum --check --strict >/dev/null
}

verify_control_release() {
  local control_dir=$1 expected_sha=$2 expected_binary=$3 manifest asset assets
  local actual_bundle_sha expected_bundle_sha
  local -a release_assets=()
  manifest="$control_dir/${RELEASE_MANIFEST##*/}"
  polymarket_verify_file "$manifest" || return 1
  verify_release_manifest "$manifest" || return 1
  assets=$(release_control_assets "$control_dir") || return 1
  while IFS= read -r asset; do
    [[ $asset != "${RELEASE_MANIFEST##*/}" ]] || return 1
    release_assets+=("$asset")
    polymarket_verify_file "$control_dir/$asset" || return 1
  done <<<"$assets"
  actual_bundle_sha=$(
    cd "$control_dir" || exit 1
    sha256sum -- "${release_assets[@]}" | sha256sum | awk '{print $1}'
  ) || return 1
  expected_bundle_sha=$(jq -er '.control_manifest.sha256' "$manifest") || return 1
  [[ $actual_bundle_sha == "$expected_bundle_sha" ]] || return 1
  [[ $(jq -er '.candidate.sha256' "$manifest") == "$expected_sha" ]] || return 1
  printf '%s  %s\n' "$expected_sha" "$expected_binary" \
    | sha256sum --check --strict >/dev/null
}

effective_exec_argv() {
  local unit=$1 raw argv
  raw=$(systemctl show --property=ExecStart --value "$unit") || return 1
  argv=$(sed -nE 's/^.*argv\[\]=([^;]+);.*$/\1/p' <<<"$raw" \
    | sed -E 's/[[:space:]]+$//')
  [[ -n $argv ]] || return 1
  printf '%s\n' "$argv"
}

proc_cmdline() {
  local pid=$1
  [[ $pid =~ ^[1-9][0-9]*$ && -r /proc/$pid/cmdline ]] || return 1
  tr '\0' ' ' <"/proc/$pid/cmdline"
}

journal_cursor() {
  local unit=$1 cursor
  journalctl --sync || return 1
  cursor=$(journalctl --unit "$unit" --lines=0 --show-cursor --no-pager \
    | sed -n 's/^-- cursor: //p') || return 1
  [[ -n $cursor ]] || return 1
  printf '%s\n' "$cursor"
}

verify_no_restart_after_cursor() {
  local unit=$1 cursor=$2 expected_invocation_id=$3
  journalctl --sync || return 1
  journalctl --unit "$unit" --after-cursor "$cursor" --output=json --no-pager \
    | jq -s -e --arg expected "$expected_invocation_id" '
      if $expected == "" then length == 0
      else
        all(.[];
          ((.MESSAGE_ID // "") != "5eb03494b6584870a536b337290809b3")
          and ((.INVOCATION_ID // "") | length == 0 or . == $expected)
          and ((._SYSTEMD_INVOCATION_ID // "") | length == 0 or . == $expected)
        )
      end
    ' >/dev/null || return 1
}

env_value() {
  local key=$1 file=${2:-$UPLOAD_ENV} count value
  count=$(grep -c "^${key}=" "$file" || true)
  [[ $count -eq 1 ]] || die "$file must contain exactly one $key"
  value=$(sed -n "s/^${key}=//p" "$file")
  [[ -n $value ]] || die "$file has an empty $key"
  printf '%s\n' "$value"
}

oss_config_sha256() {
  local file=${1:-$UPLOAD_ENV} key
  for key in OSS_BUCKET OSS_ENDPOINT OSS_REGION ALIYUN_PROFILE \
    ZSTD_TIMEOUT_SECONDS OSS_COPY_TIMEOUT_SECONDS; do
    printf '%s=%s\n' "$key" "$(env_value "$key" "$file")"
  done | sha256sum | awk '{print $1}'
}

verify_cutover_target_preflight() {
  local baseline_mode=$1 active_binary=$2 control_dir=$3 release_manifest_name=$4
  local file_verifier=$5 unit fragment expected_fragment drop_ins asset assets
  local watchdog_present=0 path
  [[ $baseline_mode == legacy_python || $baseline_mode == rust_release \
    || $baseline_mode == rust_bootstrap ]] || return 1
  [[ $baseline_mode != legacy_python || ( ! -e $active_binary && ! -L $active_binary ) ]] \
    || return 1
  secure_root_chain_or_absent "$control_dir" || return 1
  for unit in "${BASELINE_UNIT_ASSETS[@]}"; do
    expected_fragment="/etc/systemd/system/$unit"
    fragment=$(systemctl show --property=FragmentPath --value "$unit") || return 1
    [[ $fragment == "$expected_fragment" ]] || return 1
    "$file_verifier" "$expected_fragment" || return 1
    drop_ins=$(systemctl show --property=DropInPaths --value "$unit") || return 1
    [[ -z $drop_ins ]] || return 1
  done
  for path in "$WATCHDOG_BINARY" "$WATCHDOG_SERVICE_PATH" "$WATCHDOG_TIMER_PATH"; do
    [[ ! -e $path && ! -L $path ]] || ((watchdog_present += 1))
  done
  if ((watchdog_present != 0)); then
    ((watchdog_present == 3)) || return 1
    "$file_verifier" "$WATCHDOG_BINARY" || return 1
    [[ -x $WATCHDOG_BINARY ]] || return 1
    for unit in "$WATCHDOG_SERVICE" "$WATCHDOG_TIMER"; do
      expected_fragment=$WATCHDOG_SERVICE_PATH
      [[ $unit == "$WATCHDOG_TIMER" ]] && expected_fragment=$WATCHDOG_TIMER_PATH
      fragment=$(systemctl show --property=FragmentPath --value "$unit") || return 1
      [[ $fragment == "$expected_fragment" ]] || return 1
      "$file_verifier" "$expected_fragment" || return 1
      drop_ins=$(systemctl show --property=DropInPaths --value "$unit") || return 1
      [[ -z $drop_ins ]] || return 1
    done
  fi
  if [[ -e $control_dir || -L $control_dir ]]; then
    direct_directory "$control_dir" && secure_root_chain "$control_dir" || return 1
    assets=$(release_control_assets "$control_dir") || return 1
    while IFS= read -r asset; do
      [[ $asset != "$release_manifest_name" ]] || return 1
      "$file_verifier" "$control_dir/$asset" || return 1
    done <<<"$assets"
    "$file_verifier" "$control_dir/$release_manifest_name" || return 1
  fi
}

verify_contained_recovery_unit_state() {
  local baseline=$1 collector_unit=$2 active_binary=$3 file_verifier=$4
  local active_state main_pid fragment drop_ins exec_argv restarts invocation binary_sha unit
  local journal_cursor
  active_state=$(systemctl show --property=ActiveState --value "$collector_unit") || return 1
  main_pid=$(systemctl show --property=MainPID --value "$collector_unit") || return 1
  [[ $active_state == $(jq -er .active_state <<<"$baseline") && $main_pid == 0 ]] \
    || return 1
  fragment=$(systemctl show --property=FragmentPath --value "$collector_unit") || return 1
  drop_ins=$(systemctl show --property=DropInPaths --value "$collector_unit") || return 1
  exec_argv=$(effective_exec_argv "$collector_unit") || return 1
  restarts=$(systemctl show --property=NRestarts --value "$collector_unit") || return 1
  invocation=$(systemctl show --property=InvocationID --value "$collector_unit") || return 1
  [[ $fragment == $(jq -er .fragment_path <<<"$baseline") && -z $drop_ins \
    && $exec_argv == $(jq -er .exec_start <<<"$baseline") \
    && $restarts == $(jq -er .restarts <<<"$baseline") \
    && $invocation == $(jq -er .invocation_id <<<"$baseline") ]] || return 1
  [[ -f $active_binary && ! -L $active_binary && -x $active_binary ]] || return 1
  "$file_verifier" "$active_binary" || return 1
  binary_sha=$(sha256sum "$active_binary" | awk '{print $1}') || return 1
  [[ $binary_sha == $(jq -er .binary_sha256 <<<"$baseline") ]] || return 1
  # The recorded journal position is the containment generation: any baseline
  # start/stop/failure after admission appends unit records past the cursor,
  # even when the process is gone again before this re-check.
  journal_cursor=$(jq -er .journal_cursor <<<"$baseline") || return 1
  verify_no_restart_after_cursor "$collector_unit" "$journal_cursor" "" || return 1
  for unit in polymarket-reference-upload.service polymarket-reference-upload.timer \
    polymarket-market-tape-upload.service polymarket-market-tape-upload.timer; do
    [[ $(systemctl show --property=ActiveState --value "$unit") == inactive ]] || return 1
  done
}
