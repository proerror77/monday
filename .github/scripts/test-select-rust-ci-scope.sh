#!/usr/bin/env bash
# shellcheck disable=SC2016
set -euo pipefail

case ${1:-} in
  ''|--strategy-config|--production-scope|--documentation-scope|--prediction-tools) ;;
  *) printf 'unknown test scope: %s\n' "$1" >&2; exit 2 ;;
esac

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
selector="$script_dir/select-rust-ci-scope.sh"
fixtures="$script_dir/fixtures/rust-ci-scope"
tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT


run_case() {
  local name=$1 event=$2 changed=$3 ref=
  local metadata=${4:-"$fixtures/metadata.fixture"}
  local output="$tmp_dir/$name.out"
  local changed_file="$fixtures/$changed"
  [[ -f $changed_file ]] || changed_file="$tmp_dir/$changed"
  [[ $event == push ]] && ref=refs/heads/main
  # Each scenario is a fresh workflow output file, including repeated paths.
  : > "$output"
  GITHUB_REF=$ref "$selector" --event "$event" --changed-files "$changed_file" \
    --metadata "$metadata" --output "$output"
  printf '%s\n' "$output"
}

printf '%s\n' package-lock.json >"$tmp_dir/root-node.txt"
printf '%s\n' python/xs_multi_alpha/runner.py >"$tmp_dir/python-runtime.txt"
printf '%s\n' deployment/aliyun/xs-multi-alpha-hostctl.sh >"$tmp_dir/xs-hostctl.txt"
printf '%s\n' python/xs_multi_alpha/README.md >"$tmp_dir/python-readme.txt"
printf '%s\n' .github/workflows/security.yml >"$tmp_dir/unknown-workflow.txt"
printf '%s\n' .github/workflows/security-enabled.yml >"$tmp_dir/security-workflow.txt"
printf '%s\n' .github/scripts/cargo-audit-summary.sh >"$tmp_dir/audit-summary.txt"
printf '%s\n' .github/scripts/test-cargo-audit-summary.sh >"$tmp_dir/audit-summary-tests.txt"
printf '%s\n' .github/scripts/run-prediction-platform-smoke.sh >"$tmp_dir/platform-smoke-runner.txt"
printf '%s\n' .github/scripts/run-prediction-market-data-contracts.sh >"$tmp_dir/market-data-runner.txt"
printf '%s\n' .github/scripts/run-prediction-research-contracts.sh >"$tmp_dir/research-runner.txt"
printf '%s\n' .github/scripts/run-collector-control-contracts.sh >"$tmp_dir/control-scheduling.txt"
printf '%s\n' .github/scripts/ci-owner-cache.sh >"$tmp_dir/ci-owner-cache.txt"
printf '%s\n' .github/scripts/test-ci-owner-cache.sh >"$tmp_dir/ci-owner-cache-test.txt"
printf '%s\n' .github/scripts/test-collector-control-scheduling.sh >"$tmp_dir/control-scheduling-test.txt"
printf '%s\n' .github/scripts/run-collector-control-contracts.py .github/scripts/test-collector-control-scheduling.py >"$tmp_dir/control-scheduling-deletions.txt"
printf '%s\n' .github/ISSUE_TEMPLATE/engineering-change.yml >"$tmp_dir/governance-template.txt"
printf '%s\n' docs/agents/issue-tracker.md >"$tmp_dir/governance-doc.txt"
printf '%s\n' .agents/skills/monday-research-evidence-audit/SKILL.md >"$tmp_dir/skill.txt"
printf '%s\n' .agents/skills/monday-delivery-status/agents/openai.yaml >"$tmp_dir/skill-ui.txt"
printf '%s\n' AGENTS.md rust_hft/tools/collector/AGENTS.md >"$tmp_dir/agent-instructions.txt"
printf '%s\n' rust_hft/CLAUDE.md rust_hft/tools/collector/src/polymarket/reference.rs \
  >"$tmp_dir/agent-instructions-with-code.txt"
printf '%s\n' Makefile >"$tmp_dir/unknown-root.txt"
printf '%s\n' config/risk.toml >"$tmp_dir/unknown-nested.txt"
printf '%s\n' deployment/aliyun/host-rust-lob-cutover.sh >"$tmp_dir/lob-control.txt"
printf '%s\n' deployment/aliyun/polymarket-market-recorder-deploy.sh >"$tmp_dir/market-recorder-control.txt"
printf '%s\n' deployment/aliyun/polymarket-market-tape.service >"$tmp_dir/market-recorder-unit.txt"
printf '%s\n' deployment/aliyun/bybit-options-archiver.service >"$tmp_dir/unowned-unit.txt"
printf '%s\n' rust_hft/deployment/docker/Dockerfile.trading >"$tmp_dir/trading-dockerfile.txt"
printf '%s\n' rust_hft/docs/README.md >"$tmp_dir/rust-docs.txt"
printf '%s\n' rust_hft/research-core/README.md >"$tmp_dir/package-readme.txt"
printf '%s\n' rust_hft/scripts/blaze-dev.sh >"$tmp_dir/rust-shell-script.txt"
printf '%s\n' \
  .github/scripts/agent-worktree-preflight.sh \
  .github/scripts/test-agent-worktree-preflight.sh >"$tmp_dir/preflight-only.txt"

assert_flag() {
  local output=$1 flag=$2 expected=$3
  grep -qx "$flag=$expected" "$output" || {
    printf '%s: expected %s=%s\n' "$output" "$flag" "$expected" >&2
    cat "$output" >&2
    exit 1
  }
}

assert_jobs() {
  local output=$1 expected=$2
  local actual
  if grep -Eq '^clippy_(loop|handoff)=true$' "$output" && ! grep -Fqx 'jobs=,,' "$output"; then expected="${expected:+$expected,}ci/clippy-strict"; fi
  if grep -Fqx 'control=true' "$output"; then
    expected="${expected:+$expected,}ci/control-contracts"
  fi
  actual=$(sed -n 's/^jobs=//p' "$output")
  [[ $actual == ,*, ]] || {
    printf '%s: jobs output must use exact comma-delimited membership: %s\n' "$output" "$actual" >&2
    exit 1
  }
  actual=${actual#,}
  actual=${actual%,}
  [[ $(printf '%s' "$actual" | tr ',' '\n' | sort) == "$(printf '%s' "$expected" | tr ',' '\n' | sort)" ]] || {
    printf '%s: expected jobs=%s, got jobs=%s\n' "$output" "$expected" "$actual" >&2
    exit 1
  }
}

assert_owning_packages() {
  local output=$1 expected=$2 actual
  actual=$(sed -n 's/^owning_packages=//p' "$output")
  [[ $actual == ,*, ]] || {
    printf '%s: owning_packages output must use exact comma-delimited membership: %s\n' "$output" "$actual" >&2
    exit 1
  }
  actual=${actual#,}
  actual=${actual%,}
  [[ $actual == "$expected" ]] || {
    printf '%s: expected owning_packages=%s, got owning_packages=%s\n' "$output" "$expected" "$actual" >&2
    exit 1
  }
}

assert_security_jobs() {
  local output=$1 expected=$2 actual
  if grep -q '^jobs=.*ci/clippy-strict' "$output" && ! grep -q '^security_jobs=.*security/clippy-strict' "$output"; then expected=${expected/,security\/clippy-strict/}; fi
  actual=$(sed -n 's/^security_jobs=//p' "$output")
  [[ $actual == ,*, ]] || {
    printf '%s: security_jobs output must use exact comma-delimited membership: %s\n' "$output" "$actual" >&2
    exit 1
  }
  actual=${actual#,}
  actual=${actual%,}
  [[ $actual == "$expected" ]] || {
    printf '%s: expected security_jobs=%s, got security_jobs=%s\n' "$output" "$expected" "$actual" >&2
    exit 1
  }
}

for event in pull_request push; do
  for vendor_path in lib/tomlrb.rb lib/tomlrb/scanner.rb LICENSE.txt; do
    printf '%s\n' ".github/scripts/vendor/tomlrb/$vendor_path" >"$tmp_dir/toml-vendor.txt"
    vendor_scope=$(run_case "toml-vendor-${vendor_path//\//-}-$event" "$event" toml-vendor.txt)
    assert_flag "$vendor_scope" research_product none
    assert_flag "$vendor_scope" loop false
    for flag in handoff focused collector control toolchain; do assert_flag "$vendor_scope" "$flag" true; done
    grep -Fqx 'image_matrix={"include":[]}' "$vendor_scope"
    for job in ci/rust ci/ci-contracts ploy/workflow-lint; do
      grep -Fq ",$job," "$vendor_scope"
    done
    if grep -Fq ',ploy/research-release-tools,' "$vendor_scope"; then
      echo 'retired ploy/research-release-tools selected for toml-vendor' >&2; exit 1
    fi
  done
done

check_prediction_contract_runners() {
  local event output path expected_jobs
  for event in pull_request push; do
    for path in \
      .github/scripts/run-prediction-market-data-contracts.sh \
      .github/scripts/run-prediction-research-contracts.sh \
      .github/scripts/run-strategy-config-contracts.sh \
      .github/scripts/test-strategy-config-contracts.sh; do
      printf '%s\n' "$path" >"$tmp_dir/retired-contract-runner.txt"
      output=$(run_case "retired-contract-runner-$event" "$event" retired-contract-runner.txt)
      expected_jobs='ci/ci-contracts,ploy/workflow-lint'
      [[ $event != pull_request ]] || expected_jobs+=",ploy/commit-hygiene"
      assert_jobs "$output" "$expected_jobs"
      assert_flag "$output" research_product none
    done

    for path in \
      rust_hft/deployment/docker/Dockerfile.polymarket-market-recorder \
      rust_hft/deployment/docker/polymarket-market-recorder-entrypoint.sh; do
      printf '%s\n' "$path" >"$tmp_dir/recorder-docker.txt"
      output=$(run_case "recorder-docker-$event" "$event" recorder-docker.txt)
      assert_jobs "$output" ci/market-recorder-contract
      assert_flag "$output" research_product none
    done

    printf '%s\n' .github/scripts/polymarket-market-recorder-release-artifact.sh >"$tmp_dir/recorder-release-script.txt"
    output=$(run_case "recorder-release-script-$event" "$event" recorder-release-script.txt)
    expected_jobs='ci/market-recorder-contract,ci/ci-contracts,ploy/workflow-lint'
    [[ $event != pull_request ]] || expected_jobs+=",ploy/commit-hygiene"
    assert_jobs "$output" "$expected_jobs"
    assert_flag "$output" research_product none
  done
  printf 'Retired prediction contract runner and canonical recorder scope checks passed\n'
}

check_prediction_contract_runners

check_prediction_tool_scope() {
  local event path scope expected_jobs
  local metadata="$fixtures/prediction-tools.fixture"
  for event in pull_request push; do
    # Retired Wave 4D CEX offline research & DuckDB paths fail closed if tracked and otherwise stay narrow.
    for path in \
      rust_hft/alpha-harness/app/src/main.rs \
      rust_hft/alpha-harness/worker/src/main.rs \
      rust_hft/native/libduckdb-sys/src/lib.rs \
      rust_hft/research-core/Cargo.toml \
      rust_hft/research-core/artifacts/src/lib.rs \
      rust_hft/research-core/dispatch-io/src/lib.rs \
      rust_hft/research-core/ml/src/lib.rs \
      rust_hft/data-pipelines/cex-preparation/src/lib.rs \
      deployment/aliyun/research/scripts/campaign-cycle-controller.sh; do
      printf '%s\n' "$path" >"$tmp_dir/wave4d-retired.txt"
      scope=$(run_case "wave4d-retired-$event" "$event" wave4d-retired.txt "$metadata")
      expected_jobs='ci/research-foundation,ci/ci-contracts,ploy/safety-scans'
      [[ $event != pull_request ]] || expected_jobs+=",ploy/commit-hygiene"
      assert_jobs "$scope" "$expected_jobs"
      assert_owning_packages "$scope" ''
      assert_flag "$scope" loop false
      assert_flag "$scope" toolchain false
      assert_flag "$scope" research_product none
    done

    # Retired prediction research paths fail closed if tracked and otherwise stay narrow.
    for path in rust_hft/prediction-markets/crates/research-worker/src/prediction_runner.rs \
      rust_hft/prediction-markets/crates/research-operator/src/dispatch.rs \
      rust_hft/prediction-markets/crates/ploy-research/src/lib.rs \
      rust_hft/prediction-markets/migrations/001_init.sql; do
      printf '%s\n' "$path" >"$tmp_dir/prediction-retired.txt"
      scope=$(run_case "prediction-retired-$event" "$event" prediction-retired.txt "$metadata")
      expected_jobs='ploy/safety-scans'
      [[ $event != pull_request ]] || expected_jobs="ploy/commit-hygiene,$expected_jobs"
      assert_jobs "$scope" "$expected_jobs"
      assert_owning_packages "$scope" ''
      assert_flag "$scope" research_product none
    done

    # Retired Prediction documentation does not pull owning packages.
    printf '%s\n' rust_hft/prediction-markets/README.md >"$tmp_dir/prediction-tool-unrelated.txt"
    scope=$(run_case "prediction-tool-unrelated-$event" "$event" prediction-tool-unrelated.txt "$metadata")
    assert_owning_packages "$scope" ''

    # Retired prediction-markets manifest/lock paths stay narrow without rebuilding CEX images.
    for path in rust_hft/prediction-markets/Cargo.toml rust_hft/prediction-markets/Cargo.lock \
      rust_hft/prediction-markets/new-safety-input.txt; do
      printf '%s\n' "$path" >"$tmp_dir/prediction-tool-broad.txt"
      scope=$(run_case "prediction-tool-broad-$event" "$event" prediction-tool-broad.txt "$metadata")
      assert_owning_packages "$scope" ''
      assert_flag "$scope" research_product none
      expected_jobs='ploy/safety-scans'
      [[ $event != pull_request ]] || expected_jobs="ploy/commit-hygiene,$expected_jobs"
      assert_jobs "$scope" "$expected_jobs"
    done
  done

  # Tracked retired Wave 4D paths must fail closed with exit 2.
  local tracked_repo="$tmp_dir/wave4d-tracked-repo"
  for path in \
    rust_hft/alpha-harness/app/src/main.rs \
    rust_hft/native/libduckdb-sys/src/lib.rs \
    rust_hft/deployment/docker/Dockerfile.research \
    rust_hft/infra-services/core/metrics/src/lib.rs \
    rust_hft/apps/backtest/src/main.rs \
    rust_hft/research-core/cex-input/src/lib.rs \
    rust_hft/research-core/manifest/src/lib.rs \
    rust_hft/data-pipelines/core/src/lib.rs \
    deployment/aliyun/research/k8s/job.yaml; do
    rm -rf "$tracked_repo"
    mkdir -p "$tracked_repo/$(dirname "$path")"
    git -C "$tracked_repo" init -q
    printf '// retired\n' >"$tracked_repo/$path"
    git -C "$tracked_repo" add "$path"
    git -C "$tracked_repo" -c user.name=CI -c user.email=ci@example.invalid commit -qm tracked
    printf '%s\n' "$path" >"$tmp_dir/wave4d-tracked.txt"
    local tracked_status=0
    (cd "$tracked_repo" && "$selector" --event pull_request --changed-files "$tmp_dir/wave4d-tracked.txt" \
      --metadata "$metadata" --output "$tmp_dir/wave4d-tracked.out") >"$tmp_dir/wave4d-tracked.log" 2>&1 || tracked_status=$?
    [[ $tracked_status == 2 ]] || {
      printf 'tracked retired Wave 4D path did not fail closed: %s (status=%s)\n' "$path" "$tracked_status" >&2
      cat "$tmp_dir/wave4d-tracked.log" >&2
      exit 1
    }
  done
  printf 'Prediction and Wave 4D retirement scope tests passed\n'
}

check_prediction_tool_scope
[[ ${1:-} != --prediction-tools ]] || exit 0

check_documentation_scope() {
  local event package source source_only mixed unknown input
  local metadata="$fixtures/workspace-owners.fixture"
  for event in pull_request push; do
    for package in live collector; do
      if [[ $package == live ]]; then
        source=rust_hft/apps/live/src/main.rs
      else
        source=rust_hft/tools/collector/src/polymarket/reference.rs
      fi
      printf '%s\n' "$source" >"$tmp_dir/docs-source.txt"
      source_only=$(run_case "docs-$package-$event-source" "$event" docs-source.txt "$metadata")
      cat "$tmp_dir/docs-source.txt" >"$tmp_dir/docs-mixed.txt"
      printf '%s\n' \
        rust_hft/tools/collector/README.md \
        rust_hft/docs/architecture.md \
        rust_hft/research-core/README.md \
        docs/architecture/REPOSITORY_LAYOUT.md >>"$tmp_dir/docs-mixed.txt"
      mixed=$(run_case "docs-$package-$event-mixed" "$event" docs-mixed.txt "$metadata")
      # Compare every field, including security and publication scope.
      if ! diff -u "$source_only" "$mixed"; then
        printf 'ignored documentation changed %s %s scope\n' "$package" "$event" >&2
        exit 1
      fi
      assert_flag "$mixed" loop false
    done

    # Unknown Rust input still selects the broad safety coverage beside docs.
    for input in src/lib.rs research-schema.json; do
      printf '%s\n' "rust_hft/unknown-input/$input" rust_hft/research-core/README.md \
        >"$tmp_dir/docs-unknown-rust.txt"
      unknown=$(run_case "docs-unknown-rust-$event" "$event" docs-unknown-rust.txt "$metadata")
      assert_flag "$unknown" loop false
      for flag in handoff json collector control focused production_trading_image production_collector_image; do
        assert_flag "$unknown" "$flag" true
      done
    done

    # Non-Rust compile inputs keep their owning package and downstream scope.
    printf '%s\n' rust_hft/apps/live/src/lib.rs >"$tmp_dir/docs-live-source.txt"
    printf '%s\n' rust_hft/apps/live/tests/fixtures/cex-four-stage-bundle.json \
      rust_hft/research-core/README.md >"$tmp_dir/docs-live-input.txt"
    source_only=$(run_case "docs-live-source-$event" "$event" docs-live-source.txt "$metadata")
    mixed=$(run_case "docs-live-input-$event" "$event" docs-live-input.txt "$metadata")
    diff -u "$source_only" "$mixed"

    # Prediction docs do not pull in unrelated compilation jobs.
    printf '%s\n' rust_hft/tools/collector/src/polymarket/reference.rs rust_hft/prediction-markets/README.md \
      >"$tmp_dir/docs-prediction.txt"
    mixed=$(run_case "docs-prediction-$event" "$event" docs-prediction.txt "$metadata")
    assert_flag "$mixed" collector true
    assert_flag "$mixed" handoff false
  done

  printf '%s\n' .github/scripts/unknown-ci-input.sh rust_hft/research-core/README.md \
    >"$tmp_dir/docs-unknown-ci.txt"
  local status=0
  "$selector" --event pull_request --changed-files "$tmp_dir/docs-unknown-ci.txt" \
    --metadata "$metadata" --output "$tmp_dir/docs-unknown-ci.out" \
    >"$tmp_dir/docs-unknown-ci.log" 2>&1 || status=$?
  [[ $status == 2 ]] || { printf 'unknown CI input did not block selection\n' >&2; exit 1; }
  grep -Fq 'unmapped CI path: .github/scripts/unknown-ci-input.sh' "$tmp_dir/docs-unknown-ci.log"
  printf 'documentation CI scope selector tests passed\n'
}

check_documentation_scope
[[ ${1:-} != --documentation-scope ]] || exit 0

# A shell path already classified in pass one must not become a root Cargo
# package when another changed file requires dependency metadata.
check_mixed_rust_shell_scope() {
  local event owner order source source_only mixed source_jobs mixed_jobs
  local helper mode broad unknown flag shell_only
  local metadata="$fixtures/workspace-owners.fixture"
  local shell_path=rust_hft/scripts/blaze-dev.sh

  for event in pull_request push; do
    shell_only=$(run_case "shell-alone-$event" "$event" rust-shell-script.txt "$metadata")
    assert_jobs "$shell_only" ci/rust-shell-scripts
    assert_flag "$shell_only" research_product none
    for flag in loop handoff json collector control focused toolchain production_trading_image production_collector_image; do
      assert_flag "$shell_only" "$flag" false
    done

    for owner in collector live; do
      if [[ $owner == collector ]]; then
        source=rust_hft/tools/collector/src/polymarket/reference.rs
      else
        source=rust_hft/apps/live/src/main.rs
      fi
      printf '%s\n' "$source" >"$tmp_dir/mixed-shell-source.txt"
      source_only=$(run_case "mixed-shell-$owner-$event-source" "$event" mixed-shell-source.txt "$metadata")
      source_jobs=$(sed -n 's/^jobs=,\(.*\),$/\1/p' "$source_only")
      for order in source-first shell-first; do
        if [[ $order == source-first ]]; then
          printf '%s\n' "$source" "$shell_path" >"$tmp_dir/mixed-shell.txt"
        else
          printf '%s\n' "$shell_path" "$source" >"$tmp_dir/mixed-shell.txt"
        fi
        mixed=$(run_case "mixed-shell-$owner-$event-$order" "$event" mixed-shell.txt "$metadata")
        mixed_jobs=$(sed -n 's/^jobs=,\(.*\),$/\1/p' "$mixed")
        diff -u <(printf '%s\n' "$source_jobs,ci/rust-shell-scripts" | tr ',' '\n' | sort) \
          <(printf '%s\n' "$mixed_jobs" | tr ',' '\n' | sort)
        diff -u <(sed '/^jobs=/d' "$source_only") <(sed '/^jobs=/d' "$mixed")
      done
    done

    # The build drivers retain their explicit broad first-pass checks.
    source=rust_hft/tools/collector/src/polymarket/reference.rs
    for helper in cargo-scoped.sh workspace-metadata.sh; do
      for mode in alone mixed; do
        printf '%s\n' "rust_hft/scripts/$helper" >"$tmp_dir/mixed-shell-driver.txt"
        [[ $mode != mixed ]] || printf '%s\n' "$source" >>"$tmp_dir/mixed-shell-driver.txt"
        broad=$(run_case "shell-driver-$helper-$event-$mode" "$event" mixed-shell-driver.txt "$metadata")
        assert_flag "$broad" research_product none
        assert_flag "$broad" loop false
        for flag in handoff collector control; do assert_flag "$broad" "$flag" true; done
        grep -Eq '^jobs=.*,(ci/rust),' "$broad"
        grep -Eq '^jobs=.*,(ploy/safety-scans),' "$broad"
        if grep -Eq '^jobs=.*,(ploy/research-release-tools),' "$broad"; then exit 1; fi
      done
    done

    # Only the already-classified .sh paths receive this exemption.
    for unknown in future-input.json future-input.sh.disabled; do
      printf '%s\n' "rust_hft/scripts/$unknown" "$source" >"$tmp_dir/mixed-shell-unknown.txt"
      broad=$(run_case "shell-unknown-$unknown-$event" "$event" mixed-shell-unknown.txt "$metadata")
      assert_flag "$broad" loop false
      for flag in handoff collector control; do assert_flag "$broad" "$flag" true; done
      grep -Eq '^jobs=.*,(ci/rust),' "$broad"
    done
  done
  printf 'PASS: mixed shell/source edits preserve owning scope; build drivers and unknown inputs retain required checks\n'
}

check_mixed_rust_shell_scope

# Keep test consumers while separating their release impact. The fixture includes
# formula's real dev edge and synthetic dev consumers for every image selector.
production_metadata="$fixtures/production-dependencies.fixture"
printf '%s\n' rust_hft/selector-fixtures/test-input/src/lib.rs >"$tmp_dir/dev-input.txt"
printf '%s\n' rust_hft/strategy-framework/strategies/formula/src/lib.rs >"$tmp_dir/formula-input.txt"
for event in pull_request push; do
  dev_scope=$(run_case "dev-only-$event" "$event" dev-input.txt "$production_metadata")
  assert_flag "$dev_scope" loop false
  for flag in handoff collector control toolchain; do assert_flag "$dev_scope" "$flag" true; done
  assert_owning_packages "$dev_scope" hft-ci-test-input
  assert_flag "$dev_scope" research_product none
  assert_flag "$dev_scope" production_trading_image false
  assert_flag "$dev_scope" production_collector_image false
  grep -Fqx 'loop_packages=,,' "$dev_scope"
  grep -Eq '^jobs=.*,(ci/rust),' "$dev_scope"
  grep -Eq '^jobs=.*,(ci/control-contracts),' "$dev_scope"
  grep -Eq '^jobs=.*,(ci/deployment-artifacts),' "$dev_scope"
  sed -n 's/^image_matrix=//p' "$dev_scope" | jq -e '.include == []' >/dev/null
  if grep -Eq '^jobs=.*,(ci/polymarket-evidence-compiler-image),' "$dev_scope"; then
    echo 'test-only consumers selected release compilation' >&2; exit 1
  fi

  formula_scope=$(run_case "formula-$event" "$event" formula-input.txt "$production_metadata")
  assert_owning_packages "$formula_scope" hft-strategy-formula
  assert_flag "$formula_scope" loop false
  assert_flag "$formula_scope" research_product none
  assert_flag "$formula_scope" production_trading_image true
  grep -Fqx 'loop_packages=,,' "$formula_scope"
  sed -n 's/^image_matrix=//p' "$formula_scope" | jq -e 'any(.include[]; .name == "hft-core")' >/dev/null

  # Normal, build, omitted and unfamiliar kinds cannot suppress releases.
  # Optional and target-specific edges also remain conservative.
  for kind in normal build missing opaque parallel optional-target; do
    jq --arg kind "$kind" '
      .packages[].dependencies |= if $kind == "parallel" then
        . + [.[] | select(.name == "hft-ci-test-input") | .kind = null]
      else map(if .name != "hft-ci-test-input" then .
        elif $kind == "missing" then del(.kind)
        elif $kind == "normal" then .kind = null
        elif $kind == "optional-target" then .kind = null | .optional = true | .target = "cfg(windows)"
        else .kind = $kind end)
      end' "$production_metadata" >"$tmp_dir/$kind.metadata"
    release_scope=$(run_case "release-$kind-$event" "$event" dev-input.txt "$tmp_dir/$kind.metadata")
    assert_flag "$release_scope" research_product none
    assert_flag "$release_scope" production_trading_image true
    assert_flag "$release_scope" production_collector_image true
    grep -Eq '^jobs=.*,(ci/polymarket-evidence-compiler-image),' "$release_scope"
    sed -n 's/^image_matrix=//p' "$release_scope" | jq -e 'any(.include[]; .name == "hft-core")' >/dev/null
  done

  # Explicit source, image and host-control rules still override graph narrowing.
  for path in rust_hft/deployment/docker/Dockerfile.trading \
    rust_hft/.dockerignore \
    Makefile; do
    cat "$tmp_dir/dev-input.txt" >"$tmp_dir/explicit-image.txt"
    printf '%s\n' "$path" >>"$tmp_dir/explicit-image.txt"
    explicit_scope=$(run_case "explicit-$event" "$event" explicit-image.txt "$production_metadata")
    case "$path" in
      rust_hft/deployment/docker/Dockerfile.trading)
        sed -n 's/^image_matrix=//p' "$explicit_scope" | jq -e 'any(.include[]; .name == "hft-core")' >/dev/null
        assert_flag "$explicit_scope" production_trading_image true ;;
      *) assert_flag "$explicit_scope" production_collector_image true ;;
    esac
  done
done
manual_scope=$(run_case production-manual workflow_dispatch dev-input.txt "$production_metadata")
assert_flag "$manual_scope" research_product none
assert_flag "$manual_scope" loop false
assert_flag "$manual_scope" handoff true
assert_flag "$manual_scope" production_trading_image true
assert_flag "$manual_scope" production_collector_image true
for helper in compile-research-recipe.sh research-native-dependency-inputs.rb prepare-research-native-source.sh test-duckdb-build-modes.sh; do
  printf '%s\n' ".github/scripts/$helper" >"$tmp_dir/native-compile-helper.txt"
  native_output=$(run_case native-compile-helper pull_request native-compile-helper.txt)
  assert_jobs "$native_output" 'ploy/commit-hygiene,ci/ci-contracts,ploy/workflow-lint'
  assert_flag "$native_output" research_product none
  assert_flag "$native_output" toolchain false
done

if [[ ${1:-} == --production-scope ]]; then
  printf 'production dependency scope contracts passed\n'
  exit 0
fi

job_cases=(
  'collector|pull_request|collector.txt|ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
  'pinned-aliyun|pull_request|pinned-aliyun.txt|ci/market-recorder-contract,ci/rust,ploy/safety-scans'
  'pinned-aliyun-push|push|pinned-aliyun.txt|ci/market-recorder-contract,ci/rust,ploy/safety-scans'
  'future-aliyun-pin|pull_request|future-aliyun-pin.txt|ploy/safety-scans'
  'future-aliyun-markdown-pin|pull_request|future-aliyun-markdown-pin.txt|'
  'lob-control|pull_request|lob-control.txt|ploy/safety-scans'
  'market-recorder-control|pull_request|market-recorder-control.txt|ci/market-recorder-contract,ploy/safety-scans'
  'market-recorder-unit|pull_request|market-recorder-unit.txt|ci/market-recorder-contract,ci/rust,ploy/safety-scans'
  'unowned-unit|pull_request|unowned-unit.txt|ploy/safety-scans'
  'evaluator|pull_request|evaluator.txt|ploy/commit-hygiene,ploy/safety-scans'
  'shared-prediction|pull_request|shared-prediction.txt|ploy/commit-hygiene,ploy/safety-scans'
  'prediction-lock|pull_request|prediction-lock.txt|ploy/commit-hygiene,ploy/safety-scans'
  'research-dockerfile|pull_request|research-dockerfile.txt|ci/ci-contracts,ci/research-foundation'
  'campaign-controller-dockerfile|pull_request|campaign-controller-dockerfile.txt|ci/research-foundation,ci/ci-contracts,ploy/commit-hygiene,ploy/safety-scans'
  'unknown-docker|pull_request|unknown-docker.txt|ci/rust-shell-scripts,ci/rust,ci/research-foundation,ci/market-recorder-contract,ci/deployment-artifacts,ci/polymarket-evidence-compiler-image,ci/rust-hft-engine-fast-lane,ci/node-install,ci/python-runtime,ploy/commit-hygiene,ploy/safety-scans'
  'prediction-workflow|pull_request|prediction-workflow.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'
  'platform-smoke-runner|pull_request|platform-smoke-runner.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'
  'platform-smoke-runner-push|push|platform-smoke-runner.txt|ci/ci-contracts,ploy/workflow-lint'
  'root-node|pull_request|root-node.txt|ci/node-install'
  'python-runtime|pull_request|python-runtime.txt|ci/python-runtime,ploy/commit-hygiene'
  'python-runtime-push|push|python-runtime.txt|ci/python-runtime'
  'xs-hostctl|pull_request|xs-hostctl.txt|ci/python-runtime,ploy/commit-hygiene,ploy/safety-scans'
  'python-readme|pull_request|python-readme.txt|'
  'security-workflow|pull_request|security-workflow.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'
  'security-workflow-push|push|security-workflow.txt|ci/ci-contracts,ploy/workflow-lint'
  'audit-summary|pull_request|audit-summary.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'
  'audit-summary-tests|pull_request|audit-summary-tests.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'
  'control-scheduling|pull_request|control-scheduling.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene,ploy/safety-scans'
  'ci-owner-cache|pull_request|ci-owner-cache.txt|ci/rust,ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene,ploy/safety-scans,ci/deployment-artifacts'
  'ci-owner-cache-test|pull_request|ci-owner-cache-test.txt|ci/ci-contracts,ploy/workflow-lint'
  'control-scheduling-test|pull_request|control-scheduling-test.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene,ploy/safety-scans'
  'control-scheduling-deletions|pull_request|control-scheduling-deletions.txt|ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene,ploy/safety-scans'
  'governance-template|pull_request|governance-template.txt|ploy/commit-hygiene,ploy/workflow-lint'
  'governance-doc|pull_request|governance-doc.txt|ploy/commit-hygiene,ploy/workflow-lint'
  'skill|pull_request|skill.txt|ploy/commit-hygiene,ploy/workflow-lint'
  'skill-push|push|skill.txt|ploy/workflow-lint'
  'skill-ui|pull_request|skill-ui.txt|ploy/commit-hygiene,ploy/workflow-lint'
  'agent-instructions|pull_request|agent-instructions.txt|ploy/commit-hygiene'
  'agent-instructions-with-code|pull_request|agent-instructions-with-code.txt|ploy/commit-hygiene,ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
  'preflight-only|pull_request|preflight-only.txt|ploy/commit-hygiene'
  'unknown-root|pull_request|unknown-root.txt|ci/rust-shell-scripts,ci/rust,ci/research-foundation,ci/market-recorder-contract,ci/deployment-artifacts,ci/polymarket-evidence-compiler-image,ci/rust-hft-engine-fast-lane,ci/node-install,ci/python-runtime,ploy/commit-hygiene,ploy/safety-scans'
  'unknown-nested|pull_request|unknown-nested.txt|'
  'rust-docs|pull_request|rust-docs.txt|'
  'package-readme|pull_request|package-readme.txt|'
  'rust-shell-script|pull_request|rust-shell-script.txt|ci/rust-shell-scripts'
  'docs|pull_request|docs.txt|'
  'unknown-prediction|pull_request|unknown-prediction.txt|ploy/commit-hygiene,ploy/safety-scans'
  'mixed-prediction|pull_request|mixed-prediction.txt|ci/ci-contracts,ci/research-foundation,ploy/commit-hygiene,ploy/safety-scans'
  'frontend|pull_request|frontend.txt|ploy/commit-hygiene,ploy/safety-scans'
  'backtest|pull_request|backtest.txt|ci/research-foundation,ci/ci-contracts,ploy/commit-hygiene,ploy/safety-scans'
  'live-push|push|live.txt|ci/rust,ci/deployment-artifacts'
  'trading-dockerfile-push|push|trading-dockerfile.txt|ci/deployment-artifacts'
  'research-deployment-push|push|research-deployment.txt|ci/research-foundation,ci/ci-contracts,ploy/safety-scans'
  'acr-workflow-push|push|acr-workflow.txt|ci/ci-contracts,ploy/workflow-lint'
  'full|push|collector.txt|ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
)
for job_case in "${job_cases[@]}"; do
  IFS='|' read -r name event fixture expected expected_owning <<<"$job_case"
  output=$(run_case "$name" "$event" "$fixture")
  assert_jobs "$output" "$expected"
  assert_owning_packages "$output" "${expected_owning:-}"
  assert_flag "$output" selection_complete true
done

# Retired prediction-markets strategy configs stay narrow without release products.
for event in pull_request push; do
  for path in \
    rust_hft/prediction-markets/config/strategies/02-pm5d-threelayer.live.toml \
    rust_hft/prediction-markets/config/strategies/new-parameters.toml \
    rust_hft/prediction-markets/config/default.toml; do
    printf '%s\n' "$path" >"$tmp_dir/strategy-config.txt"
    output=$(run_case "strategy-config-$event" "$event" strategy-config.txt)
    expected='ploy/safety-scans'
    [[ $event != pull_request ]] || expected="ploy/commit-hygiene,$expected"
    assert_jobs "$output" "$expected"
    assert_owning_packages "$output" ''
    assert_flag "$output" research_product none
    assert_flag "$output" toolchain false
    assert_flag "$output" selection_complete true
  done
done

# The installer contract is CI policy code and must have an executable owner.
printf '%s\n' .github/workflows/test-install-ubuntu-packages.sh >"$tmp_dir/installer-contract.txt"
for event in pull_request push; do
  output=$(run_case "installer-contract-$event" "$event" installer-contract.txt)
  expected='ci/ci-contracts,ploy/workflow-lint'
  [[ $event != pull_request ]] || expected="$expected,ploy/commit-hygiene"
  assert_jobs "$output" "$expected"
  assert_owning_packages "$output" ''
  assert_flag "$output" research_product none
  assert_flag "$output" toolchain false
  assert_flag "$output" selection_complete true
done
bash "$script_dir/../workflows/test-install-ubuntu-packages.sh"
if [[ ${1:-} == --strategy-config ]]; then
  printf 'strategy configuration selector contracts passed\n'
  exit 0
fi

# The fixed probability inference and shared/prediction-venue contracts are runtime owners with real live-intake consumers.
for runtime_contract in \
  'hft-strategy-probability-reversal|rust_hft/strategy-framework/strategies/probability_reversal/src/lib.rs' \
  'hft-factor-dsl|rust_hft/research-core/factor-dsl/src/lib.rs' \
  'hft-governance-contracts|rust_hft/governance-contracts/src/lib.rs' \
  'hft-data-adapter-binance-prediction|rust_hft/data-pipelines/adapters/adapter-binance-prediction/src/lib.rs' \
  'hft-execution-adapter-binance-prediction|rust_hft/execution-gateway/adapters/adapter-binance-prediction/src/lib.rs'; do
  IFS='|' read -r package path <<<"$runtime_contract"
  printf '%s\n' "$path" >"$tmp_dir/runtime-contract-$package.txt"
  contract_scope=$(run_case "runtime-contract-$package" pull_request "runtime-contract-$package.txt")
  assert_owning_packages "$contract_scope" "$package"
  assert_flag "$contract_scope" handoff true
done
printf '%s\n' rust_hft/research-core/search-kernel/src/lib.rs >"$tmp_dir/search-kernel.txt"
search_kernel_scope=$(run_case search-kernel pull_request search-kernel.txt)
assert_flag "$search_kernel_scope" loop false
assert_flag "$search_kernel_scope" loop_packages ',,'
assert_jobs "$search_kernel_scope" 'ci/research-foundation,ci/ci-contracts,ploy/commit-hygiene,ploy/safety-scans'

# Known ACK metadata helpers must select their owning shell/workflow contracts
# without setting Cargo-impact flags or selecting images on main push. The
# production image/dependency inputs retain their own build coverage.
ack_metadata_paths=(
  .github/scripts/classify-ack-research-job.sh
  .github/scripts/test-classify-ack-research-job.sh
  .github/scripts/wait-ack-research-receipt.sh
  .github/scripts/verify-ack-rust-batch.sh
  .github/scripts/wait-ack-rust-batch.sh
  .github/scripts/test-ack-rust-batch.sh
  .github/ack-ci/receipt-public-key.pub
  .github/ack-ci/PREFLIGHT.md
  .github/scripts/verify-ack-preflight.sh
  .github/scripts/test-ack-preflight-relay.sh
  .github/scripts/test-preflight-workflow-gate.sh
  .github/workflows/ack-flow-contracts.yml
)
release_metadata_paths=(
  .github/workflows/acr-publish.yml
  .github/scripts/test-acr-publish-workflow.sh
  .github/scripts/read-release-required-checks.sh
  .github/scripts/wait-release-required-checks.sh
  .github/scripts/read-release-source.sh
  .github/scripts/test-release-source.sh
  .github/workflows/release.yml
  .github/scripts/decide-release-once.sh
  .github/scripts/read-release-published.sh
  .github/scripts/release-orchestrator-admit.sh
  .github/scripts/test-release-once.sh
  .github/scripts/write-release-record.sh
  .github/scripts/test-release-record.sh
  .github/scripts/select-acr-image-matrix.sh
)
for kind in ack release; do
  if [[ $kind == ack ]]; then infrastructure_paths=("${ack_metadata_paths[@]}"); else infrastructure_paths=("${release_metadata_paths[@]}"); fi
  for path in "${infrastructure_paths[@]}"; do
    printf '%s\n' "$path" >"$tmp_dir/infrastructure.txt"
    for event in pull_request push; do
      scoped=$(run_case infrastructure "$event" infrastructure.txt)
      expected='ci/ci-contracts,ploy/workflow-lint'
      [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
      assert_jobs "$scoped" "$expected"
      assert_owning_packages "$scoped" ''
      for flag in loop handoff json collector control focused toolchain clippy_loop clippy_handoff; do
        assert_flag "$scoped" "$flag" false
      done
      # Policy-only source still receives repository security scans; it has no
      # dependency/toolchain impact and must not trigger Cargo or image audits.
      if [[ $path == *.md ]]; then
        assert_security_jobs "$scoped" 'security/secret-detection'
      else
        assert_security_jobs "$scoped" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
      fi
    done
  done
done
# Workflow and ACK policy paths validate CI contracts without adding image
# products or retired release-tools jobs; mixed source/image inputs retain their own gates.
for event in pull_request push; do
  ack_flow_pr=$(run_case "ack-flow-pr-$event" "$event" ack-flow-pr-1266.txt)
  expected='ci/ci-contracts,ploy/workflow-lint'
  [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
  assert_jobs "$ack_flow_pr" "$expected"
  assert_security_jobs "$ack_flow_pr" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
  assert_owning_packages "$ack_flow_pr" ''
  for flag in loop handoff json collector control focused toolchain clippy_loop clippy_handoff; do
    assert_flag "$ack_flow_pr" "$flag" false
  done
  cat "$fixtures/ack-flow-pr-1266.txt" "$fixtures/collector.txt" >"$tmp_dir/ack-flow-pr-with-collector.txt"
  ack_flow_mixed=$(run_case "ack-flow-collector-$event" "$event" ack-flow-pr-with-collector.txt)
  expected='ci/ci-contracts,ploy/workflow-lint,ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
  [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
  assert_jobs "$ack_flow_mixed" "$expected"
  for flag in collector control toolchain; do assert_flag "$ack_flow_mixed" "$flag" true; done
  assert_flag "$ack_flow_mixed" loop false
  cat "$fixtures/ack-flow-pr-1266.txt" "$fixtures/research-dockerfile.txt" >"$tmp_dir/ack-flow-pr-with-image.txt"
  ack_flow_image=$(run_case "ack-flow-image-$event" "$event" ack-flow-pr-with-image.txt)
  expected='ci/ci-contracts,ci/research-foundation,ploy/workflow-lint'
  [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
  assert_jobs "$ack_flow_image" "$expected"
done

for retired_asset in \
  deployment/aliyun/research/Dockerfile.research-data \
  deployment/aliyun/research/scripts/campaign-cycle-controller.sh \
  deployment/aliyun/research/scripts/campaign-job-watch.sh \
  deployment/aliyun/research/scripts/cex-materialization-entrypoint.sh \
  deployment/aliyun/research/k8s/campaign-cycle-controller-job.example.yaml; do
  printf '%s\n' "$retired_asset" >"$tmp_dir/retired-research-asset.txt"
  for event in pull_request push; do
    asset_scope=$(run_case "retired-asset-$event" "$event" retired-research-asset.txt)
    expected='ci/research-foundation,ci/ci-contracts,ploy/safety-scans'
    [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
    assert_jobs "$asset_scope" "$expected"
    assert_flag "$asset_scope" research_product none
    for flag in loop handoff json collector control focused toolchain; do assert_flag "$asset_scope" "$flag" false; done
  done
done
for helper in verify-research-controller-image.sh test-research-controller-image.sh; do
  printf '%s\n' ".github/scripts/$helper" >"$tmp_dir/controller-image-helper.txt"
  for event in pull_request push; do
    helper_scope=$(run_case "controller-helper-$event" "$event" controller-image-helper.txt)
    expected='ci/ci-contracts,ploy/workflow-lint'
    [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
    assert_jobs "$helper_scope" "$expected"
    assert_flag "$helper_scope" toolchain false
  done
done
# Foundry seam lives in tools and has no retired research image product.
printf '%s\n' rust_hft/tools/foundry-seam/src/lib.rs >"$tmp_dir/domain-image.txt"
domain_scope=$(run_case cex-image push domain-image.txt)
grep -Fqx research_product=none "$domain_scope"
assert_owning_packages "$domain_scope" hft-foundry-seam
assert_jobs "$domain_scope" 'ci/rust'
# Live workspace metadata excludes retired alpha-* crates and preserves surviving owners.
"$script_dir/../../rust_hft/scripts/workspace-metadata.sh" >"$tmp_dir/operator-metadata.fixture"
jq -e '[.packages[] | select(.name == "alpha-engine" or .name == "alpha-harness" or .name == "alpha-store" or .name == "alpha-domain")] | length == 0' "$tmp_dir/operator-metadata.fixture" >/dev/null
for event in pull_request push; do
  native_formula=$(run_case "native-formula-$event" "$event" formula-input.txt "$tmp_dir/operator-metadata.fixture")
  assert_flag "$native_formula" research_product none
  assert_flag "$native_formula" loop false
  assert_flag "$native_formula" production_trading_image true
  assert_owning_packages "$native_formula" hft-strategy-formula
done
# Adding an infrastructure helper to real Rust work must preserve the same
# source-graph suites; the cheap path is not a short circuit for mixed changes.
printf '%s\n' .github/scripts/wait-ack-research-receipt.sh >"$tmp_dir/ack-with-collector.txt"
cat "$fixtures/collector.txt" >>"$tmp_dir/ack-with-collector.txt"
mixed_ack=$(run_case ack-with-collector pull_request ack-with-collector.txt)
assert_jobs "$mixed_ack" 'ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene,ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
for flag in collector control toolchain; do assert_flag "$mixed_ack" "$flag" true; done
assert_flag "$mixed_ack" loop false
# Unknown infrastructure is an incomplete plan, even alongside known source.
# It must emit no successful selection or compiler dispatch plan.
for unknown in .github/scripts/future-ack-unreviewed.sh .github/workflows/security.yml .github/actions/future/action.yml; do
  for event in pull_request push; do
    for mixed in false true; do
      printf '%s\n' "$unknown" >"$tmp_dir/unmapped-ci.txt"
      [[ $mixed == false ]] || cat "$fixtures/collector.txt" >>"$tmp_dir/unmapped-ci.txt"
      : >"$tmp_dir/unmapped.out"
      status=0
      "$selector" --event "$event" --changed-files "$tmp_dir/unmapped-ci.txt" \
        --metadata "$fixtures/metadata.fixture" --output "$tmp_dir/unmapped.out" \
        >"$tmp_dir/unmapped.stdout" 2>"$tmp_dir/unmapped.error" || status=$?
      [[ $status == 2 && ! -s $tmp_dir/unmapped.out && ! -s $tmp_dir/unmapped.stdout ]] || {
        echo 'unknown CI path emitted a successful/full dispatch plan' >&2; exit 1;
      }
      grep -Fq "unmapped CI path: $unknown; add its owning contract mapping before dispatch" "$tmp_dir/unmapped.error"
    done
  done
done

printf '%s\n' \
  .github/scripts/agent-worktree-preflight.sh \
  rust_hft/tools/future-rust-tool/src/lib.rs >"$tmp_dir/preflight-and-rust.txt"
preflight_and_rust=$(run_case preflight-and-rust pull_request preflight-and-rust.txt)
assert_jobs "$preflight_and_rust" 'ploy/commit-hygiene,ci/rust'
assert_owning_packages "$preflight_and_rust" 'future-rust-tool'
assert_flag "$preflight_and_rust" toolchain true

owning_package_cases=(
  'hft-foundry-seam|rust_hft/tools/foundry-seam/src/lib.rs'
  'future-rust-tool|rust_hft/tools/future-rust-tool/src/lib.rs'
)
for owning_case in "${owning_package_cases[@]}"; do
  IFS='|' read -r package path <<<"$owning_case"
  fixture="owning-$package.txt"
  printf '%s\n' "$path" >"$tmp_dir/$fixture"
  output=$(run_case "owning-$package" pull_request "$fixture")
  assert_jobs "$output" 'ci/rust'
  assert_owning_packages "$output" "$package"
  assert_flag "$output" toolchain true
done

# The measured engine and its upstream interfaces must select the lane that
# actually runs the release latency gate, including benchmark-only changes.
for path in \
  rust_hft/market-core/engine/benches/hotpath_latency_p99.rs \
  rust_hft/market-core/engine/src/lib.rs \
  rust_hft/market-core/ports/src/lib.rs \
  rust_hft/market-core/core/src/lib.rs; do
  printf '%s\n' "$path" >"$tmp_dir/engine-latency.txt"
  latency_output=$(run_case engine-latency pull_request engine-latency.txt)
  grep -q '^jobs=.*ci/rust-hft-engine-fast-lane,' "$latency_output"
done

# Retired binance-depth, binance-md, infra-services/core/metrics, backtest, and legacy research/data paths map to foundation and CI contract guards.
"$script_dir/../../rust_hft/scripts/workspace-metadata.sh" >"$tmp_dir/depth-metadata.fixture"
printf '%s\n' \
  rust_hft/market-core/binance-depth/src/book_sync.rs \
  rust_hft/tools/binance-md/src/main.rs \
  rust_hft/infra-services/core/metrics/src/lib.rs \
  rust_hft/apps/backtest/src/main.rs \
  rust_hft/research-core/cex-input/src/lib.rs \
  rust_hft/research-core/manifest/src/lib.rs \
  rust_hft/data-pipelines/core/src/lib.rs >"$tmp_dir/depth-leaf.txt"
depth_output=$(run_case depth-leaf pull_request depth-leaf.txt "$tmp_dir/depth-metadata.fixture")
assert_jobs "$depth_output" 'ci/research-foundation,ci/ci-contracts,ploy/commit-hygiene,ploy/safety-scans'

printf '%s\n' \
  rust_hft/tools/collector/src/polymarket/reference.rs \
  rust_hft/tools/future-rust-tool/src/lib.rs >"$tmp_dir/known-and-future.txt"
known_and_future=$(run_case known-and-future pull_request known-and-future.txt)
assert_jobs "$known_and_future" 'ci/rust,ci/polymarket-evidence-compiler-image,ci/deployment-artifacts'
assert_owning_packages "$known_and_future" 'future-rust-tool'

printf '%s\n' rust_hft/apps/live/src/lib.rs rust_hft/apps/live/src/main.rs \
  >"$tmp_dir/same-suite.txt"
printf '%s\n' .github/scripts/test-market-import.sh >"$tmp_dir/market-import-driver.txt"
import_driver=$(run_case market-import-driver pull_request market-import-driver.txt)
assert_jobs "$import_driver" 'ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'

# This graph contains every member and local dependency of the six locked owners,
# including control -> Alpha. Keep the smaller fixture for its existing
# scenarios, which deliberately model a different dependency graph.
owners_metadata="$fixtures/workspace-owners.fixture"
jq -e '.packages | length == 71 and (map(.name) | unique | length == 71)' "$owners_metadata" >/dev/null
workspace_inputs=(
  rust_hft/Cargo.toml
  rust_hft/workspaces.json
  rust_hft/shared/Cargo.toml
  rust_hft/data-pipelines/Cargo.toml
  rust_hft/runtime/Cargo.toml
)
for event in pull_request push; do
  for path in "${workspace_inputs[@]}"; do
    printf '%s\n' "$path" >"$tmp_dir/owner-config.txt"
    owner_config=$(run_case "owner-config-$event" "$event" owner-config.txt "$owners_metadata")
    grep -Eq '^jobs=.*,(ci/research-foundation),' "$owner_config" || {
      printf 'workspace input omitted foundation: %s %s\n' "$event" "$path" >&2
      exit 1
    }
    assert_flag "$owner_config" selection_complete true
  done
  for retired_path in \
    rust_hft/research-core/platform/src/build.rs \
    rust_hft/research-core/worker-contracts/src/lib.rs \
    rust_hft/research-core/worker-io/src/lib.rs; do
    printf '%s\n' "$retired_path" >"$tmp_dir/retired-platform-owner.txt"
    retired_owner=$(run_case "retired-platform-$event" "$event" retired-platform-owner.txt "$owners_metadata")
    expected='ci/research-foundation,ci/ci-contracts,ploy/safety-scans'
    [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
    assert_jobs "$retired_owner" "$expected"
    assert_flag "$retired_owner" toolchain false
    grep -Fqx 'research_product=none' "$retired_owner"
  done
  for retired_script in \
    .github/scripts/research-release-tools.json \
    .github/scripts/build-research-release-tools.sh \
    .github/scripts/test-research-release-tools.sh; do
    printf '%s\n' "$retired_script" >"$tmp_dir/retired-release-script.txt"
    retired_script_out=$(run_case "retired-release-script-$event" "$event" retired-release-script.txt "$owners_metadata")
    expected='ci/ci-contracts,ploy/workflow-lint'
    [[ $event == pull_request ]] && expected+=',ploy/commit-hygiene'
    assert_jobs "$retired_script_out" "$expected"
    assert_flag "$retired_script_out" toolchain false
  done
  owner_docs=$(run_case "owner-docs-$event" "$event" docs.txt "$owners_metadata")
  assert_flag "$owner_docs" toolchain false
  if grep -Eq '^jobs=.*,(ci/rust|ci/research-foundation),' "$owner_docs"; then
    echo 'docs-only owner graph selected compilation' >&2; exit 1
  fi
done

same_suite=$(run_case same-suite pull_request same-suite.txt)
assert_jobs "$same_suite" 'ci/rust,ci/deployment-artifacts'
assert_owning_packages "$same_suite" ''
assert_flag "$same_suite" focused true

all_security_jobs='security/sast-semgrep,security/cargo-audit,security/secret-presence,security/license-check,security/clippy-strict,security/cargo-machete,security/secret-detection'
assert_security_jobs "$tmp_dir/docs.out" 'security/secret-detection'
assert_security_jobs "$tmp_dir/security-workflow.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/security-workflow-push.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/audit-summary.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/audit-summary-tests.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/root-node.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/unknown-nested.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/lob-control.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/rust-shell-script.out" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/trading-dockerfile-push.out" 'security/sast-semgrep,security/secret-presence,security/container-scan,security/secret-detection'
trading_develop="$tmp_dir/trading-dockerfile-develop.out"
GITHUB_REF=refs/heads/develop "$selector" --event push \
  --changed-files "$tmp_dir/trading-dockerfile.txt" \
  --metadata "$fixtures/metadata.fixture" --output "$trading_develop"
assert_jobs "$trading_develop" 'ci/deployment-artifacts'
assert_security_jobs "$trading_develop" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
security_workflow_develop="$tmp_dir/security-workflow-develop.out"
GITHUB_REF=refs/heads/develop "$selector" --event push \
  --changed-files "$tmp_dir/security-workflow.txt" \
  --metadata "$fixtures/metadata.fixture" --output "$security_workflow_develop"
assert_jobs "$security_workflow_develop" 'ci/ci-contracts,ploy/workflow-lint'
assert_security_jobs "$security_workflow_develop" 'security/sast-semgrep,security/secret-presence,security/secret-detection'
assert_security_jobs "$tmp_dir/collector.out" "${all_security_jobs/,security\/clippy-strict/}"
assert_security_jobs "$tmp_dir/unknown-root.out" "$all_security_jobs"
security_schedule="$tmp_dir/security-schedule.out"
"$selector" --event schedule --output "$security_schedule"
assert_jobs "$security_schedule" ''
assert_security_jobs "$security_schedule" "$all_security_jobs"
security_manual="$tmp_dir/security-manual.out"
"$selector" --event workflow_dispatch --output "$security_manual"
assert_security_jobs "$security_manual" "$all_security_jobs"

collector="$tmp_dir/collector.out"
for flag in collector control toolchain; do assert_flag "$collector" "$flag" true; done
assert_flag "$collector" loop false
for flag in handoff json focused; do assert_flag "$collector" "$flag" false; done

live=$(run_case live pull_request live.txt)
for flag in handoff json focused toolchain; do assert_flag "$live" "$flag" true; done
for flag in loop collector control; do assert_flag "$live" "$flag" false; done

control=$(run_case control pull_request control.txt)
assert_jobs "$control" 'ci/rust,ploy/safety-scans'
for flag in control toolchain; do assert_flag "$control" "$flag" true; done
for flag in loop handoff json collector focused; do assert_flag "$control" "$flag" false; done

docs="$tmp_dir/docs.out"
for flag in loop handoff json collector control focused toolchain; do
  assert_flag "$docs" "$flag" false
done

full="$tmp_dir/full.out"
for flag in collector control toolchain; do assert_flag "$full" "$flag" true; done
assert_flag "$full" loop false
for flag in handoff json focused; do assert_flag "$full" "$flag" false; done

ci_workflow="$script_dir/../workflows/ci.yml"
root_toolchain="$script_dir/../../rust-toolchain.toml"
grep -Fqx 'channel = "1.98.1"' "$root_toolchain"
for workflow in \
  "$ci_workflow" \
  "$script_dir/../workflows/release-rust.yml" \
  "$script_dir/../workflows/security-enabled.yml"; do
  # Action refs are immutable SHAs after the supply-chain review. Compiler
  # version pinning is independent from the action's tag spelling.
  stable_uses=$(grep -Fc 'dtolnay/rust-toolchain@' "$workflow")
  pinned_toolchains=$(grep -Fxc '          toolchain: 1.98.1' "$workflow")
  test "$stable_uses" -eq "$pinned_toolchains"
done
# shellcheck disable=SC2016
always_condition='    if: ${{ always() }}'
grep -Fqx '    needs: selector' "$ci_workflow"
grep -Fqx "$always_condition" "$ci_workflow"
grep -Fqx "          if [[ \"\$SELECTOR_RESULT\" == success && \"\$SELECTED_COMPLETE\" == true ]] &&" "$ci_workflow"
grep -Fqx "             [[ \"\$SELECTED_JOBS\" =~ ^,[a-z0-9/-]*(,[a-z0-9/-]+)*,\$ ]] &&" "$ci_workflow"
grep -Fq 'CI selection failed or returned an invalid plan' "$ci_workflow"
grep -Fq "contains(needs.scope.outputs.jobs, ',ci/rust,')" "$ci_workflow"
[[ $(grep -Fxc '      owning_packages: ${{ steps.scope.outputs.owning_packages }}' "$ci_workflow") -eq 2 ]]
grep -Fqx '      - name: Summarize check plan' "$ci_workflow"
grep -Fq -- '- Collector control contract: %s' "$ci_workflow"
grep -Fqx '      CARGO_PROFILE_DEV_DEBUG: "0"' "$ci_workflow"
grep -Fqx '      CARGO_PROFILE_TEST_DEBUG: "0"' "$ci_workflow"
grep -Fqx '  rust_fast_gates:' "$ci_workflow"
grep -Fqx '      - rust_fast_gates' "$ci_workflow"
# Compilation caches retain external dependencies. sccache must not wrap rustc
# or write a GHA backend; pull requests restore main's cache and do not save.
for workflow in \
  "$ci_workflow" \
  "$script_dir/../workflows/ploy-ci.yml" \
  "$script_dir/../workflows/release-rust.yml" \
  "$script_dir/../workflows/security-enabled.yml" \
  "$script_dir/../workflows/acr-publish.yml" \
  "$script_dir/../workflows/docker-publish.yml"; do
  if grep -Fq 'sccache' "$workflow" || grep -Fq 'RUSTC_WRAPPER' "$workflow" || grep -Fq 'mode=max' "$workflow"; then
    echo "sccache or gha mode=max must stay out of $workflow" >&2
    exit 1
  fi
done

# Job-block extraction: lines from '^  <name>:' up to (excluding) the next
# two-space top-level job key.
job_block() {
  awk -v job="^  $1:" '$0 ~ job {found=1; next} /^  [a-z_]+:/ {found=0} found' "$ci_workflow"
}
rust_job_block=$(job_block rust)
rust_shell_scripts_block=$(job_block rust_shell_scripts)
fast_gates_block=$(job_block rust_fast_gates)
scope_job_block=$(job_block scope)
control_job_block=$(job_block control_contracts)
[ -n "$rust_job_block" ]
[ -n "$rust_shell_scripts_block" ]
[ -n "$fast_gates_block" ]
[ -n "$scope_job_block" ]

# rust_fast_gates must preserve repository policy checks for both compiled
# Rust changes and lightweight Rust shell changes.
grep -Fq "if: \${{ contains(needs.scope.outputs.jobs, ',ci/rust,') || contains(needs.scope.outputs.jobs, ',ci/rust-shell-scripts,') }}" <<<"$fast_gates_block"
grep -Fq "contains(needs.scope.outputs.jobs, ',ci/rust,')" <<<"$rust_job_block"
grep -Fq 'check-collector-test-presence.sh' <<<"$rust_job_block"
grep -Fq "if: \${{ contains(needs.scope.outputs.jobs, ',ci/rust-shell-scripts,') }}" <<<"$rust_shell_scripts_block"
grep -Fq "uses: actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5 # v4.3.1" <<<"$rust_shell_scripts_block"
grep -Fq "find rust_hft/scripts -type f -name '*.sh' -exec bash -n {} \\;" <<<"$rust_shell_scripts_block"

# The heavy owning-workspace job restores compatible inputs and saves only
# cleaned dependency paths from main. The separate fast lane keeps its cache.
grep -Fq 'uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830' <<<"$rust_job_block"
grep -Fq 'restore-keys: ${{ steps.cache-info.outputs.compat_prefix }}' <<<"$rust_job_block"
[[ $(grep -Fc 'path: ${{ steps.cache-info.outputs.cache_paths }}' <<<"$rust_job_block") -eq 2 ]]
[[ $(grep -Fc 'key: ${{ steps.cache-info.outputs.key }}' <<<"$rust_job_block") -eq 2 ]]
grep -Fq "if: \${{ github.ref == 'refs/heads/main' && success() && needs.scope.outputs.toolchain == 'true' && steps.owner-cache.outputs.cache-hit != 'true' }}" <<<"$rust_job_block"
grep -Fq 'Save trusted workspace dependency cache' <<<"$rust_job_block"
grep -Fq 'uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830' <<<"$rust_job_block"
grep -Fq 'ci-owner-cache.sh" cache-input' <<<"$rust_job_block"
fast_lane_block=$(job_block rust_hft_engine_fast_lane)
grep -Fq 'uses: Swatinem/rust-cache@' <<<"$fast_lane_block"
grep -Fq "save-if: \${{ github.ref == 'refs/heads/main' }}" <<<"$fast_lane_block"

# Suite placement is pinned both ways: fast-only work stays out of the heavy
# job, and each suite's required home is asserted positively.
if grep -Fq 'cargo-scoped.sh" fmt --check' <<<"$rust_job_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'shellcheck' <<<"$rust_job_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'test-rust-lob-control-plane.sh' <<<"$rust_job_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'test-polymarket-market-recorder-release.sh' <<<"$fast_gates_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'test-rust-lob-control-plane.sh' <<<"$fast_gates_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'test-rust-lob-recovery-queue.sh' <<<"$fast_gates_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
if grep -Fq 'shellcheck' <<<"$fast_gates_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
grep -Fq 'bash ../.github/scripts/run-collector-control-contracts.sh' <<<"$control_job_block"
grep -Fq 'test-rust-lob-control-plane.sh' "$script_dir/run-collector-control-contracts.sh"
grep -Fq 'test-rust-lob-recovery-queue.sh' "$script_dir/run-collector-control-contracts.sh"
[[ $scope_job_block != *test-* && $scope_job_block != *shellcheck* ]]
grep -Fq 'test-monday-collector-health.sh' "$script_dir/run-collector-control-contracts.sh"
grep -Fq 'shellcheck' <<<"$control_job_block"
grep -Fq 'test ! -e rust_hft/alpha-harness' <<<"$fast_gates_block"
grep -Fq 'test ! -e rust_hft/native/libduckdb-sys' <<<"$fast_gates_block"
grep -Fq 'test-polymarket-raw-ops-control-plane.sh' <<<"$rust_job_block"
grep -Fqx '      - name: Test directly changed Rust packages' "$ci_workflow"
grep -Fq 'cargo-scoped.sh" test "${args[@]}" --locked' <<<"$rust_job_block"

# The market-recorder release contract runs as its own parallel job (#568).
ci_gate_block=$(job_block ci-gate)
grep -Fqx '      - market_recorder_contract' <<<"$ci_gate_block"
grep -Fqx '      - rust_shell_scripts' <<<"$ci_gate_block"
recorder_block=$(job_block market_recorder_contract)
[ -n "$recorder_block" ]
grep -Fq 'test-polymarket-market-recorder-release.sh' <<<"$recorder_block"
grep -Fq "contains(needs.scope.outputs.jobs, ',ci/market-recorder-contract,')" <<<"$recorder_block"
if grep -Fq 'test-polymarket-market-recorder-release.sh' <<<"$rust_job_block"; then echo "unexpected duplicate CI command" >&2; exit 1; fi
grep -Fq 'ci-owner-cache.sh" cleanup' <<<"$rust_job_block"

ploy_workflow="$script_dir/../workflows/ploy-ci.yml"
grep -Fqx "  group: prediction-markets-\${{ github.ref == 'refs/heads/main' && github.run_id || github.ref }}" "$ploy_workflow"
grep -Fqx "  cancel-in-progress: \${{ github.ref != 'refs/heads/main' }}" "$ploy_workflow"
[[ $(grep -Fxc '    branches: [main, develop]' "$ploy_workflow") -eq 2 ]]
if sed -n '/^  push:$/,/^  workflow_dispatch:$/p' "$ploy_workflow" \
  | grep -Eq '^    paths(-ignore)?:'; then
  echo 'Prediction Markets CI can skip a main SHA by path' >&2
  exit 1
fi
grep -Fqx '    needs: image-smoke-selector' "$ploy_workflow"
grep -Fqx "$always_condition" "$ploy_workflow"
grep -Fqx '        working-directory: .' "$ploy_workflow"
grep -Fqx "          if [[ \"\$SELECTOR_RESULT\" == success && \"\$SELECTED_COMPLETE\" == true ]] &&" "$ploy_workflow"
grep -Fqx "             [[ \"\$SELECTED_JOBS\" =~ ^,[a-z0-9/-]*(,[a-z0-9/-]+)*,\$ ]]; then" "$ploy_workflow"
for invalid_jobs in '' ci/rust; do
  [[ $invalid_jobs =~ ^,[a-z0-9/-]*(,[a-z0-9/-]+)*,$ ]] && exit 1
done
grep -Fq 'CI selection failed or returned an invalid plan' "$ploy_workflow"
grep -Fqx '  retired-prediction-workspace-guard:' "$ploy_workflow"
grep -Fqx "            mapfile -d '' workflow_files < <(" "$ploy_workflow"
grep -Fq -- '--diff-filter=ACMR -z' "$ploy_workflow"
grep -Fqx '          if ((${#workflow_files[@]} == 0)); then' "$ploy_workflow"
grep -Fqx '          .github/scripts/lint-workflow-files.sh "${HOME}/go/bin/actionlint" "${workflow_files[@]}"' "$ploy_workflow"
grep -Fqx '          .github/scripts/test-workflow-queue-lint.sh "${HOME}/go/bin/actionlint"' "$ploy_workflow"
# Exercise the actual CI validator with valid and invalid metadata.
sed -n "/^          ruby -ryaml <<'RUBY'$/,/^          RUBY$/p" "$ploy_workflow" \
  | sed 's/^          //' >"$tmp_dir/validate-skills.sh"
test -s "$tmp_dir/validate-skills.sh"
metadata_case() {
  local label=$1 name=$2 description=$3 extra=$4 ui=$5 expected=$6 result=0
  local root="$tmp_dir/metadata-$label"
  local skill="$root/.agents/skills/$name"
  mkdir -p "$skill/agents"
  printf '%s\n' '---' "name: $name" "description: $description" "$extra" '---' 'Body' >"$skill/SKILL.md"
  printf '%s\n' "$ui" >"$skill/agents/openai.yaml"
  (cd "$root" && bash "$tmp_dir/validate-skills.sh") >"$root/result" 2>&1 || result=$?
  if [[ $expected == pass && $result != 0 || $expected == fail && $result == 0 ]]; then
    printf 'metadata case %s: expected %s, exit %s\n' "$label" "$expected" "$result" >&2
    cat "$root/result" >&2
    exit 1
  fi
}
metadata_case valid example Audit '' 'interface: {display_name: Example}' pass
metadata_case optional-interface example Audit '' 'interface: {}' pass
metadata_case underscore invalid_skill Audit '' 'interface: {}' fail
metadata_case long-name "$(printf '%065d' 0)" Audit '' 'interface: {}' fail
metadata_case angle-bracket example '"<audit>"' '' 'interface: {}' fail
metadata_case unknown-key example Audit 'unsupported: true' 'interface: {}' fail
metadata_case interface-type example Audit '' 'interface: broken' fail
metadata_case field-type example Audit '' 'interface: {display_name: 42}' fail
metadata_case short-description example Audit '' 'interface: {short_description: tiny}' fail
metadata_case prompt example Audit '' 'interface: {default_prompt: Audit this}' fail
metadata_case color example Audit '' 'interface: {brand_color: red}' fail
# The removed per-job sccache directory cache must not come back.
if grep -Fq 'path: ~/.cache/sccache' "$ploy_workflow"; then echo "unexpected sccache directory cache" >&2; exit 1; fi
ploy_job_block() {
  awk -v job="^  $1:" '$0 ~ job {found=1; next} /^  [a-z0-9-]+:/ {found=0} found' "$ploy_workflow"
}
retired_guard_block=$(ploy_job_block retired-prediction-workspace-guard)
[ -n "$retired_guard_block" ]
grep -Fq 'test ! -e rust_hft/prediction-markets' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/alpha-harness' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/native' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/research-core/Cargo.toml' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/research-core/platform' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/research-core/worker-contracts' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/research-core/worker-io' <<<"$retired_guard_block"
grep -Fq 'test ! -e deployment/aliyun/research' <<<"$retired_guard_block"
grep -Fq 'test ! -e rust_hft/deployment/docker/Dockerfile.research' <<<"$retired_guard_block"
# Docker GHA cache exports final layers only, and only from main. Pull requests
# keep cache-from so they can read that cache.
for workflow in \
  "$ci_workflow" \
  "$script_dir/../workflows/security-enabled.yml" \
  "$script_dir/../workflows/docker-publish.yml" \
  "$script_dir/../workflows/acr-publish.yml"; do
  grep -Fq 'cache-from: type=gha' "$workflow"
  grep -Fq "github.ref == 'refs/heads/main'" "$workflow"
  grep -Fq 'mode=min' "$workflow"
done
# Native test/build jobs preserve domain coverage and have no resource relay.
ruby -ryaml - "$ci_workflow" "$script_dir/../workflows/security-enabled.yml" "$ploy_workflow" <<'RUBY'
ci,security,ploy=ARGV.map{|p| YAML.safe_load(File.read(p)).fetch('jobs')}
[ci,security,ploy].each do |jobs|
  abort 'active cloud execution relay' if jobs.to_s.include?('wait-ack-') || jobs.to_s.include?('ack_research')
end
abort 'missing selected Rust domain tests' unless %w[owning handoff json collector control focused clippy_handoff].all?{|id|ci.fetch('rust').fetch('steps').any?{|s|s['id']==id}}
abort 'missing shared producer evidence' unless ci.fetch('rust').to_s.include?('write-ci-rust-evidence.sh')
abort 'Security duplicates Clippy on PR/push' unless security.fetch('clippy-strict').fetch('steps').select{|s|s.fetch('run','').include?('cargo-scoped.sh" clippy')}.all?{|s|s.fetch('if','').include?("github.event_name == 'schedule'")}
abort 'Clippy lacks same-run dependency' unless ci.fetch('clippy_strict').fetch('needs').include?('rust') && ci.fetch('clippy_strict').to_s.include?('verify-ci-rust-same-run.sh')
abort 'Security still polls native Clippy' if security.fetch('clippy-strict').to_s.include?('wait-ci-rust-evidence.sh')
%w[rust_loop_nextest_archive rust_loop_nextest_shard].each do |retired_job|
  abort "retired loop nextest job must not exist: #{retired_job}" if ci.key?(retired_job)
end
%w[rust-format audit rust-runner-lean rust-runner-full rust-market-data strategy-config-contracts rust-research-heavy research-image-binaries research-image-smoke research-release-tools].each do |retired_job|
  abort "retired ploy job must not exist: #{retired_job}" if ploy.key?(retired_job)
end
guard_job = ploy.fetch('retired-prediction-workspace-guard')
abort 'retired workspace guard must fail closed' if guard_job['continue-on-error']
abort 'retired workspace guard missing from required gate' unless ploy.fetch('prediction-markets-gate').fetch('needs').include?('retired-prediction-workspace-guard')
RUBY

deletion_repo="$tmp_dir/deletion-repo"
mkdir -p "$deletion_repo/rust_hft/tools/collector/src"
git -C "$deletion_repo" init -q
touch "$deletion_repo/rust_hft/tools/collector/src/removed.rs"
git -C "$deletion_repo" add .
git -C "$deletion_repo" -c user.name=CI -c user.email=ci@example.invalid commit -qm base
deletion_base=$(git -C "$deletion_repo" rev-parse HEAD)
rm "$deletion_repo/rust_hft/tools/collector/src/removed.rs"
git -C "$deletion_repo" add -u
git -C "$deletion_repo" -c user.name=CI -c user.email=ci@example.invalid commit -qm deletion
deletion="$tmp_dir/deletion.out"
(cd "$deletion_repo" && "$selector" --event pull_request --base "$deletion_base" \
  --head HEAD --metadata "$fixtures/metadata.fixture" --output "$deletion")
for flag in collector control toolchain; do assert_flag "$deletion" "$flag" true; done
assert_flag "$deletion" loop false

rename_repo="$tmp_dir/rename-repo"
mkdir -p "$rename_repo/rust_hft/tools/collector/src" "$rename_repo/docs"
git -C "$rename_repo" init -q
touch "$rename_repo/rust_hft/tools/collector/src/moved.rs"
git -C "$rename_repo" add .
git -C "$rename_repo" -c user.name=CI -c user.email=ci@example.invalid commit -qm base
rename_base=$(git -C "$rename_repo" rev-parse HEAD)
git -C "$rename_repo" mv rust_hft/tools/collector/src/moved.rs docs/moved.rs
git -C "$rename_repo" -c user.name=CI -c user.email=ci@example.invalid commit -qm rename
rename="$tmp_dir/rename.out"
(cd "$rename_repo" && "$selector" --event pull_request --base "$rename_base" \
  --head HEAD --metadata "$fixtures/metadata.fixture" --output "$rename")
for flag in collector control toolchain; do assert_flag "$rename" "$flag" true; done
assert_flag "$rename" loop false

gate="$script_dir/verify-ci-gate.sh"
printf '%s' '{"selector":{"result":"success"},"rust":{"result":"skipped"}}' | \
  bash "$gate" --expected-jobs ',,'
if printf '%s' '{"selector":{"result":"success"},"rust":{"result":"skipped"}}' | \
  bash "$gate" --expected-jobs ',ci/rust,' >/dev/null 2>&1; then
  echo 'CI gate accepted a skipped selected job' >&2
  exit 1
fi
printf '%s' '{"selector":{"result":"success"},"rust":{"result":"success"}}' | \
  bash "$gate" --expected-jobs ',ci/rust,'
for selected in ploy/safety-scans ploy/workflow-lint ci/rust-hft-engine-fast-lane ci/research-foundation; do
  job=${selected#*/}
  [[ $selected == ci/* ]] && job=${job//-/_}
  for state in missing skipped failure cancelled; do
    needs=$(jq -cn --arg job "$job" --arg state "$state" \
      'if $state == "missing" then {} else {($job): {result: $state}} end')
    if printf '%s' "$needs" | bash "$gate" --expected-jobs ",$selected," >/dev/null 2>&1; then
      printf 'CI gate accepted %s with state %s\n' "$selected" "$state" >&2
      exit 1
    fi
  done
  jq -cn --arg job "$job" '{($job): {result: "success"}}' | \
    bash "$gate" --expected-jobs ",$selected,"
done
printf '%s' '{"selector":{"result":"success"},"scope":{"result":"success"}}' | \
  bash "$gate" --job-prefix ci --expected-jobs ',ploy/workflow-lint,'
release_expected=',ci/rust,ci/polymarket-evidence-compiler-image,ploy/safety-scans,ci/deployment-artifacts,'
release_needs='{"selector":{"result":"success"},"scope":{"result":"success"},"rust":{"result":"success"},"polymarket_evidence_compiler_image":{"result":"success"},"deployment_artifacts":{"result":"success"}}'
printf '%s' "$release_needs" | bash "$gate" --job-prefix ci --expected-jobs "$release_expected"
for image_state in missing skipped failure; do
  bad_image_needs=$(jq -cn --argjson needs "$release_needs" --arg state "$image_state" \
    '$needs | if $state == "missing" then del(.deployment_artifacts) else .deployment_artifacts.result=$state end')
  if printf '%s' "$bad_image_needs" | bash "$gate" --job-prefix ci --expected-jobs "$release_expected" >/dev/null 2>&1; then
    printf 'Monorepo gate accepted a %s production image check\n' "$image_state" >&2
    exit 1
  fi
done
unrelated_needs='{"image-smoke-selector":{"result":"success"},"image-smoke-scope":{"result":"success"},"safety-scans":{"result":"failure"}}'
if printf '%s' "$unrelated_needs" | \
  bash "$gate" --job-prefix ploy --expected-jobs "$release_expected" >/dev/null 2>&1; then
  echo 'Prediction gate accepted an unrelated-lane failure' >&2
  exit 1
fi
if printf '%s' '{"security-selector":{"result":"success"},"security-scope":{"result":"success"},"cargo-machete":{"result":"skipped"}}' | \
  bash "$gate" --expected-jobs ',security/cargo-machete,' >/dev/null 2>&1; then
  echo 'CI gate accepted a skipped selected security job' >&2
  exit 1
fi
printf '%s' '{"security-selector":{"result":"success"},"security-scope":{"result":"success"},"cargo-machete":{"result":"success"}}' | \
  bash "$gate" --expected-jobs ',security/cargo-machete,'
if printf '%s' '{"selector":{"result":"skipped"},"rust":{"result":"skipped"}}' | \
  bash "$gate" --expected-jobs ',,' >/dev/null 2>&1; then
  echo 'CI gate accepted a skipped selector' >&2
  exit 1
fi
if printf '%s' '{"selector":{"result":"success"},"rust":{"result":"success"}}' | \
  bash "$gate" --expected-jobs ',ci/missing-job,' >/dev/null 2>&1; then
  echo 'CI gate accepted an unknown selected job' >&2
  exit 1
fi
if printf '%s' '{"selector":{"result":"failure"}}' | bash "$gate" >/dev/null 2>&1; then
  echo 'CI gate accepted a failed selected job' >&2
  exit 1
fi
if printf '%s' '{"selector":{"result":"cancelled"}}' | bash "$gate" >/dev/null 2>&1; then
  echo 'CI gate accepted a cancelled selected job' >&2
  exit 1
fi

grep -Fqx '  ci-gate:' "$ci_workflow"
grep -Fqx '    name: Monorepo CI gate' "$ci_workflow"
grep -Fqx '      - uses: actions/checkout@8ade135a41bc03ea155e62e844d188df1ea18608 # v4.1.0' "$ci_workflow"
grep -Fqx '          EXPECTED_JOBS: ${{ needs.scope.outputs.jobs }}' "$ci_workflow"
grep -Fqx "        run: printf '%s' \"\$GATE_NEEDS\" | bash .github/scripts/verify-ci-gate.sh --job-prefix ci --expected-jobs \"\$EXPECTED_JOBS\"" "$ci_workflow"
grep -Fqx '  prediction-markets-gate:' "$ploy_workflow"
grep -Fqx '    name: Prediction Markets CI gate' "$ploy_workflow"
grep -Fqx '      - uses: actions/checkout@8ade135a41bc03ea155e62e844d188df1ea18608 # v4.1.0' "$ploy_workflow"
grep -Fqx '          EXPECTED_JOBS: ${{ needs.image-smoke-scope.outputs.jobs }}' "$ploy_workflow"
grep -Fqx "        run: printf '%s' \"\$GATE_NEEDS\" | bash .github/scripts/verify-ci-gate.sh --job-prefix ploy --expected-jobs \"\$EXPECTED_JOBS\"" "$ploy_workflow"

security_workflow="$script_dir/../workflows/security-enabled.yml"
grep -Fqx '  security-selector:' "$security_workflow"
grep -Fqx '  security-scope:' "$security_workflow"
grep -Fqx '      - uses: actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803 # v6' "$security_workflow"
grep -Fq "contains(needs.security-scope.outputs.jobs, ',security/cargo-audit,')" "$security_workflow"
grep -Fq "contains(needs.security-scope.outputs.jobs, ',security/container-scan,')" "$security_workflow"
grep -Fqx '      - cargo-machete' "$security_workflow"
grep -Fqx '          EXPECTED_JOBS: ${{ needs.security-scope.outputs.jobs }}' "$security_workflow"
grep -Fqx "        run: printf '%s' \"\$GATE_NEEDS\" | bash .github/scripts/verify-ci-gate.sh --job-prefix security --expected-jobs \"\$EXPECTED_JOBS\"" "$security_workflow"
summary_upload_line=$(grep -nF '      - name: Upload summary' "$security_workflow" | cut -d: -f1)
security_gate_line=$(grep -nF '      - name: Require selected security jobs to pass' "$security_workflow" | cut -d: -f1)
((security_gate_line > summary_upload_line))

# The CI policy job runs release admission through
# test-research-image-release-artifact.sh, including test-release-once.sh.
# Keep this selector suite focused on scheduling; do not repeat admission here.

test ! -e "$script_dir/../workflows/deploy-listing-monitor.yml"
printf '%s\n' .github/workflows/deploy-listing-monitor.yml >"$tmp_dir/retired-listing-monitor.txt"
retired_listing_monitor=$(run_case retired-listing-monitor pull_request retired-listing-monitor.txt)
assert_jobs "$retired_listing_monitor" 'ci/ci-contracts,ploy/workflow-lint,ploy/commit-hygiene'

# Parser source and provenance must produce complete plans in both workflows.
for event in pull_request push; do
  for parser_file in LICENSE.txt SOURCE.json lib/tomlrb.rb; do
    printf '%s\n' ".github/scripts/vendor/tomlrb/$parser_file" >"$tmp_dir/cache-parser.txt"
    output=$(run_case cache-parser "$event" cache-parser.txt)
    assert_flag "$output" selection_complete true
    assert_flag "$output" toolchain true
    assert_flag "$output" loop false
    assert_flag "$output" handoff true
    assert_flag "$output" research_product none
    grep -q '^jobs=.*ci/ci-contracts' "$output"
    grep -q '^jobs=.*ploy/workflow-lint' "$output"
    if grep -q '^jobs=.*ploy/research-release-tools' "$output"; then
      echo 'retired ploy/research-release-tools selected for cache-parser' >&2; exit 1
    fi
  done
done

printf 'rust CI scope selector tests passed\n'

# Prediction-only work does not compile the unrelated runtime lint profiles.
# Scheduled audits and unknown root changes retain full coverage.
for name in prediction-lock evaluator; do
  assert_flag "$tmp_dir/$name.out" clippy_loop false
  assert_flag "$tmp_dir/$name.out" clippy_handoff false
  if grep -q '^security_jobs=.*security/clippy-strict' "$tmp_dir/$name.out"; then
    echo 'prediction-only change selected unrelated root Clippy' >&2; exit 1
  fi
done
assert_flag "$security_schedule" clippy_loop false
assert_flag "$security_schedule" clippy_handoff true
assert_flag "$live" clippy_loop false
assert_flag "$live" clippy_handoff true
assert_flag "$collector" clippy_loop false
