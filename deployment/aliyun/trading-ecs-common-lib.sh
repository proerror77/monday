#!/usr/bin/env bash
# Shared fail-closed host and runtime primitives for bare-metal Tokyo Trading ECS.
# Sourced by trading-ecs-hostctl.sh and trading-ecs-runtime.sh.

stat_uid() {
  if [[ $(uname -s) == Darwin ]]; then stat -f %u -- "$1"; else stat -c %u -- "$1"; fi
}

stat_gid() {
  if [[ $(uname -s) == Darwin ]]; then stat -f %g -- "$1"; else stat -c %g -- "$1"; fi
}

stat_mode() {
  if [[ $(uname -s) == Darwin ]]; then stat -f %Lp -- "$1"; else stat -c %a -- "$1"; fi
}

secure_regular_file() {
  local path=$1 max_mode=$2 expected_uid=${EXPECTED_ROOT_UID:-${EXPECTED_ROOT_UID_DEFAULT:-0}} mode
  [[ -f $path && ! -L $path ]] || return 1
  [[ $(stat_uid "$path") == "$expected_uid" ]] || return 1
  mode=$(stat_mode "$path") || return 1
  (( (8#$mode & ~8#$max_mode) == 0 ))
}

secure_directory() {
  local path=$1 expected_uid=${EXPECTED_ROOT_UID:-${EXPECTED_ROOT_UID_DEFAULT:-0}} mode
  [[ -d $path && ! -L $path ]] || return 1
  [[ $(stat_uid "$path") == "$expected_uid" ]] || return 1
  mode=$(stat_mode "$path") || return 1
  (( (8#$mode & 8#022) == 0 ))
}

canonical_directory() {
  local path=$1 canonical
  [[ $path == /* ]] || return 1
  canonical=$(cd -- "$path" 2>/dev/null && pwd -P) || return 1
  [[ $path == "$canonical" ]] || return 1
  printf '%s\n' "$canonical"
}

assert_service_static() {
  local state
  state=$(systemctl is-enabled "$SERVICE" 2>/dev/null) || return 1
  [[ $state == static ]]
}

assert_no_service_dropin_directories() {
  local root
  for root in "$@"; do
    [[ ! -e $root/$SERVICE.d ]] || return 1
  done
}

effective_exec_matches() {
  local property=$1 program=$2 argument=$3 value after_open before_close
  value=$(systemctl show "$SERVICE" --property="$property" --value) || return 1
  [[ $value == "{ path=$program ; argv[]=$program $argument ;"* \
    && $value == *'ignore_errors=no'* && $value == *' }' ]] || return 1
  after_open=${value#*\{}
  before_close=${value%\}}
  [[ $after_open != "$value" && $after_open != *'{'* \
    && $before_close != "$value" && $before_close != *'}'* ]]
}

assert_effective_service_contract() {
  local unit_path=$1 runtime_program=$2 fragment dropins restart start_post
  assert_no_service_dropin_directories \
    /etc/systemd/system /run/systemd/system /usr/local/lib/systemd/system \
    /usr/lib/systemd/system /lib/systemd/system || return 1
  fragment=$(systemctl show "$SERVICE" --property=FragmentPath --value) || return 1
  dropins=$(systemctl show "$SERVICE" --property=DropInPaths --value) || return 1
  restart=$(systemctl show "$SERVICE" --property=Restart --value) || return 1
  start_post=$(systemctl show "$SERVICE" --property=ExecStartPost --value) || return 1
  [[ $fragment == "$unit_path" && -z $dropins && $restart == no \
    && -z $start_post ]] || return 1
  assert_service_static || return 1
  effective_exec_matches ExecStartPre "$runtime_program" preflight || return 1
  effective_exec_matches ExecStart "$runtime_program" run || return 1
  effective_exec_matches ExecStop "$runtime_program" stop || return 1
  effective_exec_matches ExecStopPost "$runtime_program" ensure-stopped
}

# Verify the dedicated non-login runtime user/group is isolated from root, UID/GID 1000,
# and all other system accounts; prints "<uid>\n<gid>\n" on stdout.
trading_ecs_validate_runtime_account() {
  local runtime_user=$1 runtime_group=$2
  local passwd_record group_record all_passwd all_groups uid gid home shell
  local group_gid group_members other_name other_uid other_gid
  passwd_record=$(getent passwd "$runtime_user") || return 1
  group_record=$(getent group "$runtime_group") || return 1
  IFS=: read -r _ _ uid gid _ home shell <<<"$passwd_record"
  IFS=: read -r _ _ group_gid group_members <<<"$group_record"
  [[ $uid =~ ^[0-9]+$ && $gid =~ ^[0-9]+$ ]] || return 1
  [[ $group_gid =~ ^[0-9]+$ && $group_gid == "$gid" ]] || return 1
  [[ $uid != 0 && $uid != 1000 && $gid != 0 && $gid != 1000 ]] || return 1
  [[ $home == /nonexistent ]] || return 1
  [[ $shell == /usr/sbin/nologin || $shell == /bin/false ]] || return 1
  [[ ${group_record%%:*} == "$runtime_group" && -z $group_members ]] || return 1
  [[ $(id -g "$runtime_user") == "$gid" ]] || return 1
  all_passwd=$(getent passwd) || return 1
  while IFS=: read -r other_name _ other_uid other_gid _; do
    [[ $other_name == "$runtime_user" ]] && continue
    [[ $other_uid != "$uid" && $other_gid != "$gid" ]] || return 1
  done <<<"$all_passwd"
  all_groups=$(getent group) || return 1
  while IFS=: read -r other_name _ other_gid _; do
    [[ $other_name == "$runtime_group" ]] && continue
    [[ $other_gid != "$gid" ]] || return 1
  done <<<"$all_groups"
  printf '%s\n%s\n' "$uid" "$gid"
}

valid_image_reference() {
  local image=$1
  [[ $image =~ ^crpi-[a-z0-9]+-vpc[.]ap-northeast-1[.]personal[.]cr[.]aliyuncs[.]com/wildcard0923/hft-trading@sha256:[0-9a-f]{64}$ ]]
}

release_digest_hex() {
  valid_image_reference "$1" || return 1
  printf '%s\n' "${1##*@sha256:}"
}

image_digest_hex() {
  release_digest_hex "$1"
}

metadata_token() {
  curl -fsS --connect-timeout 2 --max-time 5 -X PUT \
    -H 'X-aliyun-ecs-metadata-token-ttl-seconds: 300' \
    http://100.100.100.200/latest/api/token
}

metadata_get() {
  local token=$1 path=$2
  curl -fsS --connect-timeout 2 --max-time 5 \
    -H "X-aliyun-ecs-metadata-token: $token" \
    "http://100.100.100.200/latest/meta-data/$path"
}

trading_ecs_load_current_env() {
  local current_file=$1
  secure_regular_file "$current_file" 0600 || return 1
  unset HFT_TRADING_IMAGE HFT_RELEASE_MANIFEST_SHA256 HFT_ACTIVATION_DIR \
    HFT_ACTIVATION_SHA256 HFT_SOURCE_REVISION
  # This file is root-owned, contains identifiers only, and is generated by hostctl.
  # shellcheck disable=SC1090
  source "$current_file"
  : "${HFT_TRADING_IMAGE:?missing HFT_TRADING_IMAGE}"
  : "${HFT_RELEASE_MANIFEST_SHA256:?missing HFT_RELEASE_MANIFEST_SHA256}"
  : "${HFT_ACTIVATION_DIR:?missing HFT_ACTIVATION_DIR}"
  : "${HFT_ACTIVATION_SHA256:?missing HFT_ACTIVATION_SHA256}"
  : "${HFT_SOURCE_REVISION:?missing HFT_SOURCE_REVISION}"
}
