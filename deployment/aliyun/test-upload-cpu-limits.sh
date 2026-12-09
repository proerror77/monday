#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "$0")" && pwd)

assert_section_setting() {
  local rel_path=$1 section=$2 key=$3 expected=$4
  awk -F= -v section="$section" -v key="$key" -v expected="$expected" '
    /^\[/ { in_section = ($0 == "[" section "]") }
    in_section && $1 == key {
      count++
      if ($2 != expected) invalid = 1
    }
    END {
      if (count != 1 || invalid) {
        printf "%s: expected one [%s] %s=%s\n", FILENAME, section, key, expected > "/dev/stderr"
        exit 1
      }
    }
  ' "$script_dir/$rel_path"
}

assert_service_setting() {
  assert_section_setting "$1" Service "$2" "$3"
}

assert_slice_setting() {
  assert_section_setting "$1" Slice "$2" "$3"
}

# Tier-2 background uploaders: preserve CPUQuota/Nice and add CPUWeight=20 + idle I/O.
upload_units=(
  polymarket-market-tape-upload.service
  polymarket-reference-upload.service
  binance-lob-archiver-upload@.service
  binance-lob-archiver-rust-upload@.service
  binance-fee-upload.service
  bybit-options-upload.service
)

for unit in "${upload_units[@]}"; do
  assert_service_setting "$unit" CPUQuota 50%
  assert_service_setting "$unit" CPUWeight 20
  assert_service_setting "$unit" Nice 10
  assert_service_setting "$unit" IOSchedulingClass idle
done

assert_service_setting binance-lob-archiver-upload@.service Slice system.slice
assert_service_setting binance-lob-archiver-rust-upload@.service Slice system.slice

assert_service_setting binance-usdm-reference-upload.service CPUQuota 20%
assert_service_setting binance-usdm-reference-upload.service CPUWeight 20
assert_service_setting binance-usdm-reference-upload.service Nice 10
assert_service_setting binance-usdm-reference-upload.service IOSchedulingClass idle

# Tier-2 watchdogs, recovery, and health patrols: yield CPU to Tier-1.
patrol_units=(
  polymarket-market-tape-upload-watchdog.service
  monday-collector-health.service
  collector-monitor.service.template
  data-completeness-check.service
)

for unit in "${patrol_units[@]}"; do
  assert_service_setting "$unit" CPUWeight 20
  assert_service_setting "$unit" Nice 10
done

assert_service_setting binance-lob-archiver-recovery@.service Slice system.slice
assert_service_setting binance-lob-archiver-recovery@.service CPUQuota 25%
assert_service_setting binance-lob-archiver-recovery@.service CPUWeight 20
assert_service_setting binance-lob-archiver-recovery@.service Nice 10
assert_service_setting binance-lob-archiver-recovery@.service IOSchedulingClass best-effort
assert_service_setting binance-lob-archiver-recovery@.service IOSchedulingPriority 7

# Tier-2 interactive SSH and user sessions.
assert_slice_setting user.slice.d/cpu-weight.conf CPUWeight 20

# Tier-1 trading runtime and live production collectors.
assert_service_setting hft-trading-ecs.service CPUWeight 1000
assert_service_setting polymarket-market-tape.service CPUWeight 1000
assert_service_setting polymarket-market-tape.service CPUQuota 100%
assert_service_setting polymarket-reference-collector.service CPUWeight 1000
assert_service_setting polymarket-reference-collector.service CPUQuota 80%
assert_service_setting binance-lob-archiver-production@.service CPUWeight 1000
assert_service_setting binance-lob-archiver-production@.service CPUQuota 80%
assert_slice_setting 'system-binance\x2dlob\x2darchiver\x2dproduction.slice' CPUWeight 1000
assert_slice_setting 'system-binance\x2dlob\x2darchiver\x2dproduction.slice' MemoryHigh 3072M
assert_slice_setting 'system-binance\x2dlob\x2darchiver\x2dproduction.slice' MemoryMax 3584M
assert_service_setting bybit-options-archiver.service CPUWeight 1000
assert_service_setting bybit-options-archiver.service CPUQuota 80%
assert_service_setting binance-usdm-account-archiver.service CPUWeight 1000
assert_service_setting binance-usdm-account-archiver.service CPUQuota 20%
assert_service_setting binance-usdm-reference-collector.service CPUWeight 1000
assert_service_setting binance-usdm-reference-collector.service CPUQuota 40%

# Shared-VM ECS hosts must never configure kernel CPU isolation or busy polling.
if grep -Enq '(^|[^A-Za-z0-9_])(isolcpus|nohz_full|BUSY_POLL)([^A-Za-z0-9_]|$)' \
  "$script_dir"/*.service \
  "$script_dir"/*.slice \
  "$script_dir"/*.template \
  "$script_dir"/user.slice.d/*.conf; then
  printf 'forbidden shared-VM kernel isolation or busy-poll directive detected\n' >&2
  exit 1
fi

printf 'PASS: two-tier CPUWeight, uploader idle I/O, user.slice drop-in, and preserved quotas\n'
