#!/usr/bin/env bash
# shellcheck disable=SC1003,SC2016
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
workflow="$script_dir/../workflows/acr-publish.yml"
dockerignore="$script_dir/../../.dockerignore"
ploy_workflow="$script_dir/../workflows/ploy-ci.yml"
ci_workflow="$script_dir/../workflows/ci.yml"
source_test_dockerfile="$script_dir/../../rust_hft/deployment/docker/Dockerfile.source-test"
source_test_entrypoint="$script_dir/../../rust_hft/deployment/docker/source-test-entrypoint.sh"
binance_lob_dockerfile="$script_dir/../../rust_hft/deployment/docker/Dockerfile.binance-lob-archiver"
trading_dockerfile="$script_dir/../../rust_hft/deployment/docker/Dockerfile.trading"
emergency_collector="$script_dir/../../rust_hft/tools/collector/local-emergency-collector.sh"
tmp_dir=$(mktemp -d)
source_test_tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir" "$source_test_tmp_dir"' EXIT

ruby -ryaml - "$workflow" "$ploy_workflow" "$ci_workflow" "$script_dir/../workflows/security-enabled.yml" <<'RUBY'
acr, ploy, ci, security = ARGV.map { |path| YAML.safe_load(File.read(path)) }
abort 'ACR queue changed' unless acr.fetch('concurrency') == {'group'=>'acr-publish-${{ github.ref }}','queue'=>'max','cancel-in-progress'=>false}
acr_selector = acr.fetch('jobs').fetch('selector')
checkout = acr_selector.fetch('steps').find { |step| step.fetch('uses','').start_with?('actions/checkout@') }
abort 'selector needs complete main history' unless checkout.fetch('with') == {'ref'=>'refs/heads/main','fetch-depth'=>0}
abort 'ACR source planning compiles software' if acr_selector.to_s.match?(/\bcargo\s+(build|test|check|clippy|run)\b/)
dispatch = (acr['on'] || acr[true]).fetch('workflow_dispatch').fetch('inputs')
options = dispatch.fetch('target').fetch('options')
%w[all research-release-tools research-source-test hft-trading binance-lob-archiver polymarket-raw-ops polymarket-evidence-compiler polymarket-market-recorder].each do |target|
  abort "missing ACR dispatch target: #{target}" unless options.include?(target)
end
%w[research-products research-runner campaign-cycle-controller].each do |retired|
  abort "retired research ACR target remains: #{retired}" if options.include?(retired)
end
[acr, ploy, ci, security].each do |doc|
  doc.fetch('jobs').each do |id, job|
    abort "public ACK runner exposure: #{id}" if job.fetch('runs-on','').to_s.match?(/self-hosted|monday-ack-research/)
  end
  abort 'retired private ACK wait remains in active CI' if doc.to_s.include?('wait-ack-research-receipt.sh')
end
fast = ci.fetch('jobs').fetch('rust_fast_gates')
abort 'static Fast dispatches compute' if fast.to_s.include?('wait-ack') || fast.to_s.include?('ack_research')
abort 'static Fast compiles research' if fast.to_s.match?(/\bcargo\s+(build|test|check|clippy)\b/)
[[ploy, 'research-release-tools'], [acr, 'research-release-tools']].each do |doc, id|
  job = doc.fetch('jobs').fetch(id)
  abort 'release tools lost bookworm ABI binding' unless job.fetch('container').fetch('image') == 'rust:1.98.1-bookworm@sha256:c49256cbe5ea0188bc658a689500d70c41eb51f009a7a7be209caf60a944f3ec'
  abort 'release tools lost builder script' unless job.fetch('steps').any? { |s| s.fetch('run','').include?('build-research-release-tools.sh') }
end
job = acr.fetch('jobs').fetch('publish-ordinary')
build = job.fetch('steps').find { |step| step['name'] == 'Build and push' }
abort 'image build or push errors are suppressed' if job.key?('continue-on-error') || build.key?('continue-on-error')
options = build.fetch('with')
abort 'read-only delivery lost cache restoration' unless options.fetch('cache-from') == 'type=gha,scope=acr-${{ matrix.repository }}'
expected = "${{ github.ref == 'refs/heads/main' && github.event_name == 'workflow_dispatch' && format('type=gha,mode=min,scope=acr-{0},ignore-error=true', matrix.repository) || '' }}"
abort 'read-only event exports cache or optional export can cancel push' unless options.fetch('cache-to') == expected
abort 'cache policy disables registry publication' unless options.fetch('push') == true
verify = job.fetch('steps').find { |step| step['name'] == 'Record verified ACR publication' }
abort 'cache policy removed mandatory publication readback' unless verify && !verify.key?('continue-on-error') && !verify.key?('if')
abort 'cache policy grants cache write authority' if job.key?('cache-mode') || acr.key?('cache-mode')
source = acr.fetch('jobs').fetch('publish-source-test')
abort 'source test lost offline fixed profile' unless source.fetch('steps').any? { |s| s.fetch('run','').include?('docker run --rm --network none') }
RUBY

grep -Fq 'Revalidate current main before publication' "$workflow"
grep -Fq '.github/scripts/wait-release-required-checks.sh "$SOURCE_REVISION" current-main' "$workflow"
if grep -Fq 'research-data-service' "$workflow"; then echo 'release refers to unimplemented data service image' >&2; exit 1; fi
grep -Fqx 'FROM rust:1.98.1-bookworm AS builder' "$trading_dockerfile"
test ! -e "$emergency_collector"
test ! -e "$script_dir/../../rust_hft/deployment/docker/Dockerfile.research"
test ! -e "$script_dir/../../deployment/aliyun/research"

grep -Fqx 'FROM rust:1.98-bullseye@sha256:4730e387a220a08a365c77da3096544dde214f9d796c16284d4be45438cad4a9 AS builder' "$binance_lob_dockerfile"
grep -Fqx 'ENV RUST_VERSION=1.98.1' "$binance_lob_dockerfile"
grep -Fq 'rustup toolchain install 1.98.1 --profile minimal --no-self-update \' "$binance_lob_dockerfile"
grep -Fqx '    && rustup default 1.98.1 \' "$binance_lob_dockerfile"
grep -Fqx "    && rustc --version | grep -E '^rustc 1\\.98\\.1 '" "$binance_lob_dockerfile"

for publish_target in all hft-trading binance-lob-archiver polymarket-evidence-compiler polymarket-market-recorder; do
  : >"$tmp_dir/matrix-output"
  TARGET="$publish_target" GITHUB_OUTPUT="$tmp_dir/matrix-output" bash "$script_dir/select-acr-image-matrix.sh"
  sed -n 's/^matrix=//p' "$tmp_dir/matrix-output" >"$tmp_dir/matrix.json"
  ruby -rjson - "$tmp_dir/matrix.json" "$publish_target" <<'RUBY'
rows = JSON.parse(File.read(ARGV[0])).fetch('include')
expected = ARGV[1] == 'all' ? %w[hft-trading binance-lob-archiver polymarket-evidence-compiler polymarket-market-recorder] : [ARGV[1]]
abort 'ordinary publication matrix mismatch' unless rows.map { |r| r.fetch('repository') }.sort == expected.sort
abort 'unexpected research_artifact flag in ordinary matrix' unless rows.all? { |r| r['research_artifact'] == false }
RUBY
done

# Selector still owns approved source-test SHA/profile/tag.
grep -Fqx '      source_test_profile: ${{ steps.source.outputs.source_test_profile }}' "$workflow"
grep -Fqx '      source_test_tag: ${{ steps.source.outputs.source_test_tag }}' "$workflow"
grep -Fqx '          SOURCE_TEST_SOURCE_SHA: ${{ inputs.source_test_source_sha }}' "$workflow"
grep -Fqx '          SOURCE_TEST_PROFILE: ${{ inputs.source_test_profile }}' "$workflow"
grep -Fqx 'FROM rust:1.98.1-bookworm@sha256:9a73a5088750b4c95158ab26629c854c3d6fc4b173cb7bc8079ad252d8ed7bfa AS source-test' "$source_test_dockerfile"
grep -Fq 'groupadd --gid 1000 research' "$source_test_dockerfile"
grep -Fqx '    && useradd --create-home --uid 1000 --gid 1000 research' "$source_test_dockerfile"
grep -Fqx 'COPY --chown=research:research source/rust_hft/ /work/' "$source_test_dockerfile"
grep -Fqx 'RUN cargo fetch --manifest-path runtime/Cargo.toml --locked && chown -R research:research "$CARGO_HOME"' "$source_test_dockerfile"
grep -Fqx 'USER 1000:1000' "$source_test_dockerfile"
grep -Fqx '    CARGO_HOME=/opt/monday-source-test-cargo \' "$source_test_dockerfile"
grep -Fqx 'ENTRYPOINT ["/usr/local/bin/monday-source-test"]' "$source_test_dockerfile"
grep -Fqx 'export CARGO_BUILD_JOBS=2' "$source_test_entrypoint"
grep -Fqx 'export CARGO_TARGET_DIR=/tmp/monday-source-test-target' "$source_test_entrypoint"
test "$(grep -n -F 'RUN cargo fetch --manifest-path runtime/Cargo.toml --locked && chown -R research:research "$CARGO_HOME"' "$source_test_dockerfile" | cut -d: -f1)" \
  -lt "$(grep -n '^ENV CARGO_NET_OFFLINE=true$' "$source_test_dockerfile" | cut -d: -f1)"
grep -Fqx 'source/rust_hft/config/secrets.yaml' "$dockerignore"
grep -Fqx 'source/rust_hft/clickhouse_credentials.txt' "$dockerignore"
if grep -Eqi 'credential|secret|api[_-]?key|password|access[_-]?token' "$source_test_dockerfile" "$source_test_entrypoint"; then
  printf 'source-test image contract mentions a credential surface\n' >&2
  exit 1
fi

mkdir -p "$source_test_tmp_dir/bin"
mkdir -p "$source_test_tmp_dir/cargo-home"
printf '%s\n' \
  '#!/usr/bin/env bash' \
  'if [[ "$*" == *" -- --list" ]]; then' \
  '  if [[ "${SOURCE_TEST_EMPTY_LIST:-}" == true ]]; then exit 0; fi' \
  '  printf "%s\\n" "approved::test: test"' \
  'else' \
  '  printf "%s\\n" "$*"' \
  'fi' >"$source_test_tmp_dir/bin/cargo"
chmod 0755 "$source_test_tmp_dir/bin/cargo"
CARGO_HOME="$source_test_tmp_dir/cargo-home" XDG_RUNTIME_DIR="$source_test_tmp_dir" \
  PATH="$source_test_tmp_dir/bin:$PATH" sh "$source_test_entrypoint" binance-bstocks-attestation \
  >"$source_test_tmp_dir/binance-source-test.out"
diff -u <(printf '%s\n' 'test --manifest-path runtime/Cargo.toml --offline --locked -p hft-runtime --lib tokenized_security_requires_runtime_owned_attestation') \
  "$source_test_tmp_dir/binance-source-test.out"
CARGO_HOME="$source_test_tmp_dir/cargo-home" XDG_RUNTIME_DIR="$source_test_tmp_dir" \
  PATH="$source_test_tmp_dir/bin:$PATH" sh "$source_test_entrypoint" bybit-spot \
  >"$source_test_tmp_dir/bybit-source-test.out"
diff -u <(printf '%s\n' 'test --manifest-path runtime/Cargo.toml --offline --locked -p hft-execution-adapter-bybit --lib') \
  "$source_test_tmp_dir/bybit-source-test.out"
if SOURCE_TEST_EMPTY_LIST=true CARGO_HOME="$source_test_tmp_dir/cargo-home" XDG_RUNTIME_DIR="$source_test_tmp_dir" \
  PATH="$source_test_tmp_dir/bin:$PATH" sh "$source_test_entrypoint" binance-bstocks-attestation >/dev/null 2>&1; then
  printf 'source-test entrypoint accepted a profile with no matching tests\n' >&2
  exit 1
fi
if CARGO_HOME="$source_test_tmp_dir/cargo-home" XDG_RUNTIME_DIR="$source_test_tmp_dir" \
  PATH="$source_test_tmp_dir/bin:$PATH" sh "$source_test_entrypoint" arbitrary-profile >/dev/null 2>&1; then
  printf 'source-test entrypoint accepted an unapproved profile\n' >&2
  exit 1
fi
if CARGO_HOME="$source_test_tmp_dir/cargo-home" XDG_RUNTIME_DIR="$source_test_tmp_dir" \
  PATH="$source_test_tmp_dir/bin:$PATH" sh "$source_test_entrypoint" bybit-spot extra >/dev/null 2>&1; then
  printf 'source-test entrypoint accepted extra arguments\n' >&2
  exit 1
fi

printf 'ACR ordinary image, release-tools, and source-test contracts passed\n'
