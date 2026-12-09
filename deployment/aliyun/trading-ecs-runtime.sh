#!/usr/bin/env bash
set -Eeuo pipefail

export LC_ALL=C

readonly CURRENT_FILE_DEFAULT=/etc/monday/hft-trading-current.env
readonly ACTIVATION_ROOT_DEFAULT=/opt/monday/activations
readonly RELEASE_ROOT_DEFAULT=/opt/monday/releases/hft-trading
readonly CONTROL_ROOT_DEFAULT=/opt/monday/control/hft-trading
readonly STATE_ROOT_DEFAULT=/var/lib/monday/hft-trading
readonly SECRET_ROOT_DEFAULT=/run/monday/trading-secrets
readonly CONTAINER_NAME=monday-hft-trading
readonly EXPECTED_ROOT_UID_DEFAULT=0
readonly HFT_RUNTIME_USER_DEFAULT=mondayhft
readonly HFT_RUNTIME_GROUP_DEFAULT=mondayhft
readonly EXPECTED_REGION=ap-northeast-1
readonly EXPECTED_HOST_OS=ubuntu
readonly EXPECTED_HOST_VERSION=26.04
readonly EXPECTED_ARCH=amd64
readonly EXPECTED_RAM_ROLE=MondayTradingEcsRole
readonly HOSTCTL_PROGRAM=/usr/local/sbin/monday-hft-trading-hostctl
readonly UNIT_PATH=/etc/systemd/system/monday-hft-trading.service
# shellcheck disable=SC2034 # Consumed by sourced trading-ecs-common-lib.sh.
readonly SERVICE=monday-hft-trading.service

die() {
  printf 'hft-trading runtime preflight failed: %s\n' "$*" >&2
  exit 1
}

TRADING_ECS_SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
if [[ -f "$TRADING_ECS_SCRIPT_DIR/trading-ecs-common-lib.sh" \
  && ! -L "$TRADING_ECS_SCRIPT_DIR/trading-ecs-common-lib.sh" ]]; then
  TRADING_ECS_COMMON_LIB="$TRADING_ECS_SCRIPT_DIR/trading-ecs-common-lib.sh"
else
  TRADING_ECS_COMMON_LIB="${CONTROL_ROOT:-$CONTROL_ROOT_DEFAULT}/trading-ecs-common-lib.sh"
fi
if [[ ! -f $TRADING_ECS_COMMON_LIB || -L $TRADING_ECS_COMMON_LIB ]]; then
  die "missing direct trading-ecs-common-lib.sh: $TRADING_ECS_COMMON_LIB"
fi
# shellcheck disable=SC1090
source "$TRADING_ECS_COMMON_LIB"

secure_directory_chain() {
  local path=$1 current=/ component
  local -a components
  [[ $path == /* ]] || return 1
  secure_directory / || return 1
  [[ $path == / ]] && return 0
  IFS=/ read -r -a components <<<"${path#/}"
  for component in "${components[@]}"; do
    [[ -n $component && $component != . && $component != .. ]] || return 1
    current=${current%/}/$component
    secure_directory "$current" || return 1
  done
}

validate_bare_host_identity_values() {
  local host_os=$1 host_version=$2 architecture=$3 region=$4 role=$5 instance_id=$6
  [[ $host_os == "$EXPECTED_HOST_OS" \
    && $host_version == "$EXPECTED_HOST_VERSION" \
    && $architecture == "$EXPECTED_ARCH" \
    && $region == "$EXPECTED_REGION" \
    && $role == "$EXPECTED_RAM_ROLE" \
    && $instance_id =~ ^i-[a-z0-9]+$ ]]
}

verify_bare_tokyo_host() {
  local token role region instance_id architecture
  # shellcheck disable=SC1091
  source /etc/os-release
  systemctl is-active --quiet kubelet && return 1
  [[ ! -e /var/lib/kubelet/kubeconfig ]] || return 1
  architecture=$(dpkg --print-architecture) || return 1
  token=$(metadata_token) || return 1
  region=$(metadata_get "$token" region-id) || return 1
  role=$(metadata_get "$token" ram/security-credentials/) || return 1
  role=${role%%$'\n'*}
  instance_id=$(metadata_get "$token" instance-id) || return 1
  validate_bare_host_identity_values "${ID:-}" "${VERSION_ID:-}" \
    "$architecture" "$region" "$role" "$instance_id"
}

validate_selected_control_assets() {
  local manifest=$1 runtime_path=$2 hostctl_path=$3 policy_path=$4 unit_path=$5
  local common_lib_path=$6
  local control_names runtime_sha hostctl_sha policy_sha unit_sha common_lib_sha
  secure_regular_file "$manifest" 0444 || return 1
  secure_regular_file "$runtime_path" 0555 || return 1
  secure_regular_file "$hostctl_path" 0555 || return 1
  secure_regular_file "$policy_path" 0444 || return 1
  secure_regular_file "$unit_path" 0444 || return 1
  secure_regular_file "$common_lib_path" 0444 || return 1
  [[ $(stat_mode "$runtime_path") == 555 \
    && $(stat_mode "$hostctl_path") == 555 \
    && $(stat_mode "$policy_path") == 444 \
    && $(stat_mode "$unit_path") == 444 \
    && $(stat_mode "$common_lib_path") == 444 ]] || return 1
  control_names=$(awk '
    NF != 2 || $1 !~ /^[0-9a-f]{64}$/ || $2 !~ /^[A-Za-z0-9._-]+$/ { exit 2 }
    { print $2 }
  ' "$manifest") || return 1
  [[ $control_names == $'hft-trading-ecs.service\ntrading-ecs-common-lib.sh\ntrading-ecs-hostctl.sh\ntrading-ecs-paper-shadow-policy.jq\ntrading-ecs-runtime.sh' ]] \
    || return 1
  runtime_sha=$(awk '$2 == "trading-ecs-runtime.sh" { print $1 }' "$manifest")
  hostctl_sha=$(awk '$2 == "trading-ecs-hostctl.sh" { print $1 }' "$manifest")
  policy_sha=$(awk '$2 == "trading-ecs-paper-shadow-policy.jq" { print $1 }' "$manifest")
  unit_sha=$(awk '$2 == "hft-trading-ecs.service" { print $1 }' "$manifest")
  common_lib_sha=$(awk '$2 == "trading-ecs-common-lib.sh" { print $1 }' "$manifest")
  [[ $runtime_sha =~ ^[0-9a-f]{64}$ \
    && $hostctl_sha =~ ^[0-9a-f]{64}$ \
    && $policy_sha =~ ^[0-9a-f]{64}$ \
    && $unit_sha =~ ^[0-9a-f]{64}$ \
    && $common_lib_sha =~ ^[0-9a-f]{64}$ ]] || return 1
  [[ $(sha256sum "$runtime_path" | awk '{print $1}') == "$runtime_sha" \
    && $(sha256sum "$hostctl_path" | awk '{print $1}') == "$hostctl_sha" \
    && $(sha256sum "$policy_path" | awk '{print $1}') == "$policy_sha" \
    && $(sha256sum "$unit_path" | awk '{print $1}') == "$unit_sha" \
    && $(sha256sum "$common_lib_path" | awk '{print $1}') == "$common_lib_sha" ]]
}

runtime_account_ids() {
  trading_ecs_validate_runtime_account \
    "$HFT_RUNTIME_USER_DEFAULT" "$HFT_RUNTIME_GROUP_DEFAULT"
}

validate_activation_manifest() {
  local activation_dir=$1
  local manifest=$activation_dir/activation.sha256
  local activation_root=${ACTIVATION_ROOT:-$ACTIVATION_ROOT_DEFAULT}
  local actual_names manifest_names required path expected_uid mode
  local canonical_root canonical_activation
  expected_uid=${EXPECTED_ROOT_UID:-$EXPECTED_ROOT_UID_DEFAULT}
  canonical_root=$(canonical_directory "$activation_root") || return 1
  canonical_activation=$(canonical_directory "$activation_dir") || return 1
  [[ $canonical_root == "$activation_root" \
    && $canonical_activation == "$activation_dir" \
    && $activation_dir == "$activation_root"/* ]] || return 1
  secure_directory_chain "$activation_dir" || return 1
  secure_regular_file "$manifest" 0444 || return 1
  [[ -z $(find "$activation_dir" -type l -print -quit) ]] || return 1
  while IFS= read -r -d '' path; do
    [[ $(stat_uid "$path") == "$expected_uid" ]] || return 1
    mode=$(stat_mode "$path") || return 1
    (( (8#$mode & 8#022) == 0 )) || return 1
  done < <(find "$activation_dir" \( -type f -o -type d \) -print0)

  manifest_names=$(awk '
    NF != 2 || $1 !~ /^[0-9a-f]{64}$/ || $2 !~ /^[A-Za-z0-9._\/-]+$/ ||
      $2 ~ /^\// || $2 ~ /(^|\/)\.\.?(\/|$)/ { exit 2 }
    { print $2 }
  ' "$manifest") || return 1
  [[ -n $manifest_names ]] || return 1
  [[ $(printf '%s\n' "$manifest_names" | LC_ALL=C sort -u) == "$manifest_names" ]] \
    || return 1
  actual_names=$(cd "$activation_dir" && find . -type f \
    ! -path ./activation.sha256 -print | sed 's#^./##' | LC_ALL=C sort) || return 1
  [[ $actual_names == "$manifest_names" ]] || return 1
  for required in \
    config/system.yaml \
    deployment/bundle.json \
    deployment/envelope.json \
    deployment/policy.json \
    deployment/trusted-keys.json; do
    printf '%s\n' "$manifest_names" | grep -Fxq "$required" || return 1
  done
  while IFS= read -r path; do
    [[ -f $activation_dir/$path && ! -L $activation_dir/$path ]] || return 1
  done <<<"$manifest_names"
  (cd "$activation_dir" && sha256sum --check --strict activation.sha256 >/dev/null) \
    || return 1
}

validate_paper_shadow_authority() {
  local activation_dir=$1 control_root=${CONTROL_ROOT:-$CONTROL_ROOT_DEFAULT}
  jq -e -s --slurpfile policy "$activation_dir/deployment/policy.json" \
    -f "$control_root/trading-ecs-paper-shadow-policy.jq" \
    "$activation_dir/deployment/envelope.json" >/dev/null
}

validate_runtime_secrets() {
  local activation_dir=${1:-}
  local secret_root=${SECRET_ROOT:-$SECRET_ROOT_DEFAULT}
  local runtime_env=$secret_root/runtime.env
  local feedback_key=$secret_root/feedback-signing-key.hex
  local fs_type runtime_env_fs feedback_key_fs api_prefixes secret_prefixes grpc_token
  local binance_account_json policy_venue
  local expected_uid runtime_uid runtime_gid
  local runtime_ids
  expected_uid=${EXPECTED_ROOT_UID:-$EXPECTED_ROOT_UID_DEFAULT}
  canonical_directory "$secret_root" >/dev/null || return 1
  secure_directory "$secret_root" || return 1
  [[ $(stat_mode "$secret_root") == 750 ]] || return 1
  runtime_ids=$(runtime_account_ids) || return 1
  [[ $runtime_ids == *$'\n'* && ${runtime_ids#*$'\n'} != *$'\n'* ]] || return 1
  runtime_uid=${runtime_ids%%$'\n'*}
  runtime_gid=${runtime_ids#*$'\n'}
  [[ $runtime_uid =~ ^[0-9]+$ && $runtime_gid =~ ^[0-9]+$ ]] || return 1
  [[ $runtime_uid != 0 && $runtime_uid != 1000 \
    && $runtime_gid != 0 && $runtime_gid != 1000 ]] || return 1
  [[ $(stat_uid "$secret_root") == "$expected_uid" ]] || return 1
  [[ $(stat_gid "$secret_root") == "$runtime_gid" ]] || return 1
  fs_type=$(findmnt -n -o FSTYPE --target "$secret_root") || return 1
  [[ $fs_type == tmpfs ]] || return 1
  runtime_env_fs=$(findmnt -n -o FSTYPE --target "$runtime_env") || return 1
  feedback_key_fs=$(findmnt -n -o FSTYPE --target "$feedback_key") || return 1
  [[ $runtime_env_fs == tmpfs && $feedback_key_fs == tmpfs ]] || return 1
  secure_regular_file "$runtime_env" 0440 || return 1
  secure_regular_file "$feedback_key" 0440 || return 1
  [[ ${runtime_env%/*} == "$secret_root" && ${feedback_key%/*} == "$secret_root" ]] \
    || return 1
  [[ $(stat_mode "$runtime_env") == 440 ]] || return 1
  [[ $(stat_mode "$feedback_key") == 440 ]] || return 1
  [[ $(stat_gid "$runtime_env") == "$runtime_gid" ]] || return 1
  [[ $(stat_gid "$feedback_key") == "$runtime_gid" ]] || return 1
  [[ $(wc -l <"$feedback_key") -eq 1 ]] || return 1
  grep -Eq '^[0-9a-f]{64}$' "$feedback_key" || return 1
  grep -Eq '^HFT_GRPC_AUTH_TOKEN=.+$' "$runtime_env" || return 1
  if ! awk -F= '
    !/^[A-Z_][A-Z0-9_]*=.+$/ { exit 1 }
    seen[$1]++ { exit 1 }
    $1 == "HFT_GRPC_AUTH_TOKEN" { grpc++; next }
    $1 == "HFT_SECRET_BINANCE_ACCOUNT_JSON" { next }
    $1 ~ /^HFT_SECRET_[A-Z0-9][A-Z0-9_]*_(API_KEY|SECRET)$/ { next }
    { exit 1 }
    END { if (grpc != 1) exit 1 }
  ' "$runtime_env"; then
    return 1
  fi
  api_prefixes=$(sed -n 's/^HFT_SECRET_\([A-Z0-9_]*\)_API_KEY=.*/\1/p' \
    "$runtime_env" | LC_ALL=C sort -u) || return 1
  secret_prefixes=$(sed -n 's/^HFT_SECRET_\([A-Z0-9_]*\)_SECRET=.*/\1/p' \
    "$runtime_env" | LC_ALL=C sort -u) || return 1
  [[ $api_prefixes == "$secret_prefixes" ]] || return 1
  binance_account_json=$(sed -n 's/^HFT_SECRET_BINANCE_ACCOUNT_JSON=//p' \
    "$runtime_env") || return 1
  if [[ -z $api_prefixes && -z $binance_account_json ]]; then
    [[ -n $activation_dir ]] || return 1
    policy_venue=$(jq -er '.venue | ascii_downcase' \
      "$activation_dir/deployment/policy.json") || return 1
    case $policy_venue in
      bybit|bybit_linear) ;;
      *) return 1 ;;
    esac
    validate_paper_shadow_authority "$activation_dir" || return 1
  fi
  if [[ -n $binance_account_json ]]; then
    ! grep -Eq '^HFT_SECRET_BINANCE_(API_KEY|SECRET)=' "$runtime_env" || return 1
    jq -e '
      type == "object"
      and (keys | sort) == ["api_key", "runtime_account_id", "secret"]
      and all(.runtime_account_id, .api_key, .secret; type == "string" and test("[^[:space:]]"))
    ' <<<"$binance_account_json" >/dev/null || return 1
  fi
  if grep -Eq '^[A-Za-z_][A-Za-z0-9_]*=$|^[[:space:]]|[[:space:]]$' "$runtime_env"; then
    return 1
  fi
  grpc_token=$(sed -n 's/^HFT_GRPC_AUTH_TOKEN=//p' "$runtime_env") || return 1
  [[ ${#grpc_token} -ge 32 \
    && ! $grpc_token =~ ^[[:space:]] \
    && ! $grpc_token =~ [[:space:]]$ ]] || return 1
}

validate_runtime_account_binding() {
  local activation_dir=$1 secret_root=${SECRET_ROOT:-$SECRET_ROOT_DEFAULT}
  local binance_account_json policy_venue runtime_account_id
  policy_venue=$(jq -er '.venue | ascii_downcase' \
    "$activation_dir/deployment/policy.json") || return 1
  case $policy_venue in
    binance|binance_spot|binance_futures) ;;
    *) return 0 ;;
  esac
  binance_account_json=$(sed -n 's/^HFT_SECRET_BINANCE_ACCOUNT_JSON=//p' \
    "$secret_root/runtime.env") || return 1
  [[ -n $binance_account_json ]] || return 1
  runtime_account_id=$(jq -er '.runtime_account_id' <<<"$binance_account_json") || return 1
  jq -e --arg runtime_account_id "$runtime_account_id" \
    '.account_id == $runtime_account_id' \
    "$activation_dir/deployment/policy.json" >/dev/null
}

load_current() {
  local current_file=${HFT_CURRENT_FILE:-$CURRENT_FILE_DEFAULT}
  trading_ecs_load_current_env "$current_file" || die "invalid current release file"
}

preflight() {
  local release_root=${RELEASE_ROOT:-$RELEASE_ROOT_DEFAULT}
  local control_root=${CONTROL_ROOT:-$CONTROL_ROOT_DEFAULT}
  local digest_hex release_file release_dir activation_sha
  local control_manifest expected_control_manifest
  assert_effective_service_contract "$UNIT_PATH" "${BASH_SOURCE[0]}" \
    || die "effective systemd service no longer matches the reviewed static unit"
  verify_bare_tokyo_host || die "host identity no longer matches the reviewed Tokyo ECS contract"
  load_current
  valid_image_reference "$HFT_TRADING_IMAGE" || die "image is not the Tokyo VPC ACR hft-trading digest reference"
  [[ $HFT_SOURCE_REVISION =~ ^[0-9a-f]{40}$ ]] || die "invalid source revision"
  [[ $HFT_RELEASE_MANIFEST_SHA256 =~ ^[0-9a-f]{64}$ ]] || die "invalid release manifest identity"
  digest_hex=$(image_digest_hex "$HFT_TRADING_IMAGE")
  release_file=$release_root/$digest_hex/$HFT_RELEASE_MANIFEST_SHA256/hft-trading-ecs-release.json
  release_dir=${release_file%/*}
  secure_regular_file "$release_file" 0444 || die "missing immutable staged release"
  secure_regular_file "$release_file.sha256" 0444 || die "missing staged release checksum"
  [[ $(wc -l <"$release_file.sha256") -eq 1 ]] || die "invalid staged release checksum"
  [[ $(sha256sum "$release_file" | awk '{print $1}') == "$HFT_RELEASE_MANIFEST_SHA256" ]] \
    || die "staged release identity mismatch"
  [[ $(<"$release_file.sha256") == "$HFT_RELEASE_MANIFEST_SHA256  hft-trading-ecs-release.json" ]] \
    || die "staged release checksum mismatch"
  jq -e --arg image "$HFT_TRADING_IMAGE" --arg source "$HFT_SOURCE_REVISION" '
    .schema == "monday.hft_trading_ecs_release.v1" and
    .image.reference == $image and .source_revision == $source
  ' "$release_file" >/dev/null || die "staged release identity mismatch"
  control_manifest=$release_dir/trading-ecs-control-assets.sha256
  secure_regular_file "$control_manifest" 0444 || die "missing staged control manifest"
  expected_control_manifest=$(jq -er '.control_manifest.sha256' "$release_file") \
    || die "release has no control manifest identity"
  [[ $(sha256sum "$control_manifest" | awk '{print $1}') == "$expected_control_manifest" ]] \
    || die "staged control manifest mismatch"
  validate_selected_control_assets "$control_manifest" "${BASH_SOURCE[0]}" \
    "$HOSTCTL_PROGRAM" "$control_root/trading-ecs-paper-shadow-policy.jq" \
    "$UNIT_PATH" "$control_root/trading-ecs-common-lib.sh" \
    || die "installed control assets do not match the selected release"
  validate_activation_manifest "$HFT_ACTIVATION_DIR" || die "activation manifest is invalid"
  activation_sha=$(sha256sum "$HFT_ACTIVATION_DIR/activation.sha256" | awk '{print $1}')
  [[ $activation_sha == "$HFT_ACTIVATION_SHA256" ]] || die "activation identity mismatch"
  validate_paper_shadow_authority "$HFT_ACTIVATION_DIR" || die "activation is not fail-closed Paper/Shadow"
  validate_runtime_secrets "$HFT_ACTIVATION_DIR" || die "RAM-role injected tmpfs secrets are absent or unsafe"
  validate_runtime_account_binding "$HFT_ACTIVATION_DIR" \
    || die "Binance credential account does not match activation account"
  docker image inspect "$HFT_TRADING_IMAGE" --format '{{json .RepoDigests}}' \
    | jq -e --arg image "$HFT_TRADING_IMAGE" 'index($image) != null' >/dev/null \
    || die "digest-pinned image is not staged locally"
}

run_container() {
  local state_root=${STATE_ROOT:-$STATE_ROOT_DEFAULT}
  local secret_root=${SECRET_ROOT:-$SECRET_ROOT_DEFAULT}
  local activation_id state_dir runtime_uid runtime_gid runtime_ids
  preflight
  runtime_ids=$(runtime_account_ids) \
    || die "dedicated runtime account is absent or unsafe"
  [[ $runtime_ids == *$'\n'* && ${runtime_ids#*$'\n'} != *$'\n'* ]] \
    || die "dedicated runtime account is invalid"
  runtime_uid=${runtime_ids%%$'\n'*}
  runtime_gid=${runtime_ids#*$'\n'}
  activation_id=$HFT_ACTIVATION_SHA256
  state_dir=$state_root/$activation_id
  install -d -o root -g root -m 0750 "$state_root"
  install -d -o "$runtime_uid" -g "$runtime_gid" -m 0700 "$state_dir"
  exec docker run --rm --pull never \
    --name "$CONTAINER_NAME" \
    --publish 127.0.0.1::9090/tcp \
    --publish 127.0.0.1::9092/tcp \
    --read-only \
    --user "$runtime_uid:$runtime_gid" \
    --cap-drop ALL \
    --security-opt no-new-privileges:true \
    --pids-limit 512 \
    --cpu-shares 26214 \
    --ulimit nofile=65536:65536 \
    --ulimit core=0:0 \
    --stop-signal SIGINT \
    --stop-timeout 60 \
    --tmpfs "/tmp:rw,noexec,nosuid,nodev,size=64m,mode=0700,uid=$runtime_uid,gid=$runtime_gid" \
    --log-driver journald \
    --env HFT_ENV=production \
    --mount "type=bind,src=$HFT_ACTIVATION_DIR,dst=/activation,readonly" \
    --mount "type=bind,src=$state_dir,dst=/app/state" \
    --mount "type=bind,src=$secret_root/runtime.env,dst=/run/secrets/hft/runtime.env,readonly" \
    --mount "type=bind,src=$secret_root/feedback-signing-key.hex,dst=/run/secrets/hft/feedback-signing-key.hex,readonly" \
    --entrypoint /bin/sh \
    "$HFT_TRADING_IMAGE" \
    -euc 'while IFS= read -r secret; do export "$secret"; done < /run/secrets/hft/runtime.env; unset secret; policy_venue=$(jq -er ".venue | ascii_downcase" /activation/deployment/policy.json); case "$policy_venue" in binance|binance_spot|binance_futures) runtime_account_id=$(printf %s "${HFT_SECRET_BINANCE_ACCOUNT_JSON:?}" | jq -er .runtime_account_id); policy_account_id=$(jq -er .account_id /activation/deployment/policy.json); [ "$runtime_account_id" = "$policy_account_id" ];; esac; if [ -n "${HFT_SECRET_BINANCE_ACCOUNT_JSON:-}" ]; then export HFT_SECRET_BINANCE_API_KEY=$(printf %s "$HFT_SECRET_BINANCE_ACCOUNT_JSON" | jq -er .api_key) HFT_SECRET_BINANCE_SECRET=$(printf %s "$HFT_SECRET_BINANCE_ACCOUNT_JSON" | jq -er .secret); unset HFT_SECRET_BINANCE_ACCOUNT_JSON; fi; unset policy_venue runtime_account_id policy_account_id; exec /usr/local/bin/hft-live "$@"' \
    hft-live \
    --config /activation/config/system.yaml \
    --deployment-envelope /activation/deployment/envelope.json \
    --strategy-bundle /activation/deployment/bundle.json \
    --deployment-policy /activation/deployment/policy.json \
    --deployment-trusted-keys /activation/deployment/trusted-keys.json \
    --deployment-nonce-ledger /app/state/nonces.jsonl \
    --deployment-audit-log /app/state/audit.jsonl \
    --deployment-feedback-log /app/state/feedback.jsonl \
    --deployment-feedback-signing-key /run/secrets/hft/feedback-signing-key.hex \
    --deployment-feedback-key-id runtime-feedback-1 \
    --metrics-port 9090
}

container_state() {
  local running names
  if running=$(docker container inspect --format '{{.State.Running}}' \
    "$CONTAINER_NAME" 2>/dev/null); then
    [[ $running == true || $running == false ]] || return 1
    printf '%s\n' "$running"
    return 0
  fi

  # An inspect failure is safe only when the daemon is healthy and an exact-name
  # listing independently proves that no stale container exists.
  docker info >/dev/null 2>&1 || return 1
  names=$(docker container ls --all --filter "name=^/${CONTAINER_NAME}$" \
    --format '{{.Names}}') || return 1
  [[ -z $names ]] || return 1
  printf 'absent\n'
}

assert_stopped() {
  local state
  state=$(container_state) || return 1
  # Cutover preflight requires absence, not merely a stopped orphan.
  [[ $state == absent ]]
}

stop_container() {
  local state
  state=$(container_state) || return 1
  case $state in
    absent) return 0 ;;
    true) docker stop --time 60 "$CONTAINER_NAME" >/dev/null || return 1 ;;
    false) ;;
    *) return 1 ;;
  esac
  # docker run --rm normally removes the container after stop. ExecStopPost is
  # still the fail-closed cleanup backstop if removal has not completed yet.
  state=$(container_state) || return 1
  [[ $state == absent || $state == false ]]
}

ensure_stopped() {
  local state
  state=$(container_state) || return 1
  if [[ $state != absent ]]; then
    docker rm --force "$CONTAINER_NAME" >/dev/null || return 1
  fi
  assert_stopped
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  case ${1:-} in
    preflight) preflight ;;
    run) run_container ;;
    stop) stop_container ;;
    ensure-stopped) ensure_stopped ;;
    assert-stopped) assert_stopped ;;
    *) die "usage: $0 preflight|run|stop|ensure-stopped|assert-stopped" ;;
  esac
fi
