#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# This mode validates the separate CEX operator, scientific worker and data preparation graphs.
mode=all
if (($#)); then
  if [[ $# != 1 || $1 != --cex-products ]]; then
    echo 'usage: test-rust-workspaces.sh [--cex-products]' >&2
    exit 2
  fi
  mode=cex-products
fi

cex_graph_failure() {
  local assertion=$1 graph=$2
  printf 'CEX dependency assertion failed: %s\n' "$assertion" >&2
  printf 'Actual related package features from %s:\n' "${graph##*/}" >&2
  awk -F'|' '
    $1 ~ /^(alpha-(harness|engine|onnx-evaluator)|hft-(cex-research-worker|research-ml|research-dispatch-io|research-platform|research-worker-(contracts|io)|infer-onnx|collector|binance-depth|data-adapter-[a-z-]+)|burn[^ ]*|clickhouse|ort) / {
      print; found=1
    }
    END {if (!found) print "<no related package rows>"}
  ' "$graph" | LC_ALL=C sort -u >&2
  exit 1
}

check_cex_feature() {
  local product=$1 graph=$2 package=$3 feature=$4 state=$5
  # The final delimiter keeps Cargo's duplicate marker outside the feature list.
  if ! awk -F'|' -v package="$package" -v feature="$feature" -v state="$state" '
    $1 ~ ("^" package " ") {
      found=1
      enabled=index("," $2 ",", "," feature ",") > 0
      if (NF != 3 || enabled != (state == "enabled")) invalid=1
    }
    END {exit (!found || invalid)}
  ' "$graph"; then
    cex_graph_failure "$product $package/$feature must be $state" "$graph"
  fi
}

check_cex_products() {
  # {f} includes active package features forwarded by the selected product.
  # Separate roots preserve the actual operator and worker feature selections.
  cargo tree --manifest-path "$root/rust_hft/research-core/Cargo.toml" \
    -p alpha-harness --locked --edges normal --prefix none --color never \
    --format '{p}|{f}|' >"$work/cex-operator.tree"
  if grep -Eq '^(burn|ort |alpha-onnx-evaluator |hft-(infer-onnx|research-ml) )' "$work/cex-operator.tree"; then
    cex_graph_failure 'operator must exclude training and ONNX implementations' "$work/cex-operator.tree"
  fi
  if grep -Eq '^(hft-collector |clickhouse |hft-data-adapter-|hft-binance-depth )' "$work/cex-operator.tree"; then
    cex_graph_failure 'operator must exclude acquisition, ClickHouse and venue adapters' "$work/cex-operator.tree"
  fi
  cargo tree --manifest-path "$root/rust_hft/data-pipelines/Cargo.toml" \
    -p hft-cex-data-preparation --locked --edges normal --prefix none --color never \
    --format '{p}|{f}|' >"$work/cex-preparation.tree"
  if grep -Eq '^(alpha-|burn(-[a-z-]+)? |ort |hft-(research-platform|research-dispatch-io|research-ml|cex-research-worker|execution-adapter-[a-z-]+) )' "$work/cex-preparation.tree"; then
    cex_graph_failure 'data preparation must exclude research execution, scheduling and trading' "$work/cex-preparation.tree"
  fi

  cargo tree --manifest-path "$root/rust_hft/research-core/Cargo.toml" \
    -p hft-cex-research-worker --locked --edges normal --prefix none --color never \
    --format '{p}|{f}|' >"$work/cex-worker.tree"
  if grep -Eq '^(hft-collector |clickhouse |hft-data-adapter-|hft-binance-depth )' "$work/cex-worker.tree"; then
    cex_graph_failure 'worker must exclude acquisition, ClickHouse and venue adapters' "$work/cex-worker.tree"
  fi
  if grep -Eq '^(hft-research-dispatch-io|hft-research-platform) ' "$work/cex-worker.tree"; then
    cex_graph_failure 'worker must exclude the control application and cluster operations' "$work/cex-worker.tree"
  fi
  if ! grep -q '^hft-research-ml ' "$work/cex-worker.tree"; then
    cex_graph_failure 'worker must include hft-research-ml' "$work/cex-worker.tree"
  fi
  for package in burn-core burn-autodiff burn-ndarray burn-nn burn-optim; do
    if ! grep -q "^$package " "$work/cex-worker.tree"; then
      cex_graph_failure "worker must include $package" "$work/cex-worker.tree"
    fi
  done
  if grep -Eq '^burn(-candle|-cuda|-rocm|-wgpu|-router)? ' "$work/cex-worker.tree"; then
    cex_graph_failure 'worker must use direct CPU components without the backend facade' "$work/cex-worker.tree"
  fi
  check_cex_feature worker "$work/cex-worker.tree" alpha-harness scientific enabled
  check_cex_feature worker "$work/cex-worker.tree" alpha-engine fitting enabled
  check_cex_feature worker "$work/cex-worker.tree" alpha-harness default disabled
  check_cex_feature worker "$work/cex-worker.tree" alpha-harness operator disabled
  printf 'CEX operator, scientific worker and data preparation dependency contracts passed\n'
}

if [[ $mode == cex-products ]]; then
  check_cex_products
  exit 0
fi

"$root/rust_hft/scripts/workspace-metadata.sh" >"$work/metadata.json"
jq -e '[.packages[].name] | length == (unique | length)' "$work/metadata.json" >/dev/null
# ADR-0005: MDN Foundry is Monday's only Ontology engine; the retired V3 schema crate must not return.
if [[ -e "$root/rust_hft/shared/ontology-schema" ]]; then
  echo 'retired V3 ontology schema directory must not exist (ADR-0005)' >&2; exit 1
fi
if jq -e '.packages[] | select(.name == "hft-ontology-schema")' "$work/metadata.json" >/dev/null; then
  echo 'retired hft-ontology-schema package must not appear in workspace metadata (ADR-0005)' >&2; exit 1
fi
# Transitional prediction-markets workspace is completely retired (Wave 2C).
# Live Polymarket market-tape recording now lives in canonical hft-collector.
for retired_dir in \
  rust_hft/prediction-markets \
  rust_hft/deployment/docker/Dockerfile.prediction-research; do
  if [[ -e "$root/$retired_dir" ]]; then
    echo "retired prediction-markets path must not exist: $retired_dir" >&2; exit 1
  fi
done
if jq -e '.workspaces[] | select(.id == "prediction" or .manifest == "prediction-markets/Cargo.toml")' "$root/rust_hft/workspaces.json" >/dev/null; then
  echo 'retired prediction workspace must not appear in rust_hft/workspaces.json' >&2; exit 1
fi
if jq -e '.packages[] | select(.name == "new-ploy-runner" or (.name | startswith("ploy-")) or (.name | startswith("hft-prediction-research-")))' "$work/metadata.json" >/dev/null; then
  echo 'retired ploy-* or prediction-research package must not appear in workspace metadata' >&2; exit 1
fi
MONDAY_CARGO_DRY_RUN=1 "$root/rust_hft/scripts/cargo-scoped.sh" check \
  -p hft-data -p hft-cex-research-input -p hft-research-platform -p hft-live --locked >"$work/plan.jsonl"
jq -se 'length==4 and all(.[]; index("--locked")!=null) and
  ([.[] | .[3]] | unique | length)==4' "$work/plan.jsonl" >/dev/null
if "$root/rust_hft/scripts/cargo-scoped.sh" check -p missing-package --locked >"$work/rejected" 2>&1; then
  echo 'unknown owner was admitted' >&2; exit 1
fi
if "$root/rust_hft/scripts/cargo-scoped.sh" check -p hft-data -p hft-live --features json-simd >"$work/rejected" 2>&1; then
  echo 'ambiguous cross-workspace feature matrix was admitted' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-cex-research-input --locked --edges normal --prefix none >"$work/input.tree"
if grep -E '^(burn|tract-|ort |sqlx-|axum |reqwest |hft-(collector|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/input.tree"; then
  echo 'scientific input pulls database, transport, control, training or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" \
  -p hft-backtest --locked --edges normal --prefix none >"$work/backtest.tree"
if grep -E '^(hft-research-platform |alpha-|hft-research-ml |burn|ort )' "$work/backtest.tree"; then
  echo 'backtest depends on retired research, ML, or control platform crates' >&2; exit 1
fi
# CEX control verifies immutable evidence without compiling a fitter or ONNX.
cargo tree --manifest-path "$root/rust_hft/research-core/Cargo.toml" \
  -p alpha-engine --no-default-features --locked --edges normal --prefix none >"$work/cex-control.tree"
if grep -E '^(burn|ort |alpha-onnx-evaluator |hft-(infer-onnx|research-ml) )' "$work/cex-control.tree"; then
  echo 'CEX evidence verification pulls a training or ONNX implementation' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-cex-research-input --features streaming --locked --edges normal --prefix none >"$work/cex-input.tree"
if grep -E '^(burn|ort |alpha-onnx-evaluator |hft-(infer-onnx|research-ml) )' "$work/cex-input.tree"; then
  echo 'Immutable CEX input readers pull a scientific implementation' >&2; exit 1
fi
check_cex_products
# Paused PG/CH research platform subsystems and foundation templates are retired (Wave 4B).
for retired_platform_path in \
  deployment/aliyun/research/foundation \
  rust_hft/research-core/platform/sql \
  rust_hft/research-core/platform/src/postgres.rs \
  rust_hft/research-core/platform/src/clickhouse.rs \
  rust_hft/research-core/platform/src/bin/research-orchestrator.rs \
  rust_hft/research-core/platform/src/bin/researchctl.rs \
  rust_hft/research-core/platform/src/bin/research-prepare.rs \
  rust_hft/research-core/platform/src/bin/research-session.rs \
  rust_hft/research-core/platform/src/bin/research-artifact-gateway.rs \
  rust_hft/research-core/platform/src/bin/research-release-capability-broker.rs; do
  if [[ -e "$root/$retired_platform_path" ]]; then
    echo "retired paused research platform path must not exist: $retired_platform_path" >&2; exit 1
  fi
done
for profile in default native-admission,release-verification publisher; do
  options=()
  [[ $profile == default ]] || options=(--features "$profile")
  cargo tree --manifest-path "$root/rust_hft/research-core/platform/Cargo.toml" \
    -p hft-research-platform "${options[@]}" --locked --edges normal --prefix none >"$work/control.tree"
  if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn|ort |hft-(collector|research-ml|research-agent-improvement|data|backtest|cex-research-worker) |parquet |sqlx-|axum |jsonwebtoken |clickhouse )' "$work/control.tree"; then
    echo 'control pulls scientific domain, acquisition, training, Parquet, SQLx, Axum, JWT, or ClickHouse' >&2; exit 1
  fi
done
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-research-worker-contracts --locked --edges normal --prefix none >"$work/worker-contracts.tree"
if grep -E '^(alpha-|burn|ort |reqwest |tokio |zip |parquet |sqlx|axum |hft-(collector|data|research-platform|research-worker-io|research-dispatch-io|research-ml|execution-adapter-[a-z-]+) )' "$work/worker-contracts.tree"; then
  echo 'worker contracts import IO, control, science or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-research-worker-io --locked --edges normal --prefix none >"$work/worker-io.tree"
if grep -E '^(alpha-|burn|ort |parquet |sqlx|axum |hft-(collector|data|research-platform|research-dispatch-io|research-ml|execution-adapter-[a-z-]+) )' "$work/worker-io.tree"; then
  echo 'worker IO imports control, science, acquisition or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-research-agent-contracts --locked --edges normal --prefix none >"$work/agent-contracts.tree"
if grep -E '^(alpha-|burn|ort |parquet |tokio |reqwest |axum |sqlx|hft-(collector|research-platform|research-ml|data|execution-adapter-[a-z-]+) )' "$work/agent-contracts.tree"; then
  echo 'researcher contracts pull science, transport, database or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/research-core/Cargo.toml" \
  -p hft-research-agent-improvement --locked --edges normal --prefix none >"$work/agent-improvement.tree"
if grep -E '^(alpha-|burn|ort |parquet |tokio |reqwest |axum |sqlx|hft-(collector|research-platform|research-ml|data|execution-adapter-[a-z-]+) )' "$work/agent-improvement.tree"; then
  echo 'configuration consumer pulls scientific engines, control, transport or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-fs-safety --locked --edges normal --prefix none >"$work/fs-safety.tree"
if grep -E '^(reqwest |zip |tokio |sqlx-|axum |clickhouse |redis |burn|ort )' "$work/fs-safety.tree"; then
  echo 'hft-fs-safety must remain zero-network and zero-async' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
  -p hft-model-runtime --locked --edges normal --prefix none >"$work/model-runtime.tree"
if grep -E '^(hft-research-manifest |chrono |reqwest |tokio |burn|ort |sqlx-|axum |clickhouse |redis )' "$work/model-runtime.tree"; then
  echo 'hft-model-runtime must remain a pure inference runtime without research manifest schemas' >&2; exit 1
fi
for features in formula-strategy,binance full; do
  cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" -p hft-live \
    --no-default-features --features "$features" --locked --edges normal --prefix none >"$work/live.tree"
  if grep -E '^(alpha-(domain|engine|store|onnx-evaluator|harness) |burn(-[a-z-]+)? |hft-(collector|foundry-seam|research-manifest|research-platform|research-ml) )' "$work/live.tree"; then
    echo 'live imports research manifest, foundry seam, control, evaluation or training' >&2; exit 1
  fi
done
# Production Dockerfile.trading profile and default hft-runtime must stay free of research manifest, foundry seam, and external DB clients.
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" -p hft-live \
  --features grpc,polymarket --locked --edges normal --prefix none >"$work/live-prod.tree"
if grep -E '^(hft-(foundry-seam|research-manifest) |clickhouse |redis |alpha-(domain|engine|store|onnx-evaluator|harness) |burn(-[a-z-]+)? |hft-(collector|research-platform|research-ml) )' "$work/live-prod.tree"; then
  echo 'production hft-live profile imports foundry seam, research manifest, ClickHouse, Redis, or research stacks' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" -p hft-runtime \
  --locked --edges normal --prefix none >"$work/runtime-default.tree"
if grep -E '^(hft-(foundry-seam|research-manifest) |clickhouse |redis )' "$work/runtime-default.tree"; then
  echo 'default hft-runtime imports foundry seam, research manifest, ClickHouse, or Redis' >&2; exit 1
fi
# ADR-0005 & §7.3: no live hot-path crate may ever depend on hft-foundry-seam,
# and hft-foundry-seam must remain strictly external (zero engine/execution adapters).
for hotpath_pkg in \
  hft-engine \
  hft-runtime \
  hft-risk \
  hft-oms-core \
  hft-portfolio-core \
  hft-execution \
  hft-strategy-formula \
  hft-strategy-probability-reversal; do
  cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" -p "$hotpath_pkg" \
    --locked --edges normal --prefix none >"$work/hotpath-${hotpath_pkg}.tree"
  if grep -E '^hft-foundry-seam ' "$work/hotpath-${hotpath_pkg}.tree"; then
    echo "live hot-path crate $hotpath_pkg must never depend on hft-foundry-seam (ADR-0005)" >&2; exit 1
  fi
done
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" -p hft-foundry-seam \
  --locked --edges normal --prefix none >"$work/foundry-seam.tree"
if grep -E '^(hft-(live|engine|runtime|execution|execution-adapter-[a-z-]+) |alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? )' "$work/foundry-seam.tree"; then
  echo 'hft-foundry-seam must remain strictly external to hft-live, engine, execution adapters, and alpha-harness' >&2; exit 1
fi
# Depth acquisition and book sequencing must not compile the order-loop engine.
for selection in 'data-pipelines/Cargo.toml hft-collector' 'data-pipelines/Cargo.toml hft-binance-md' 'shared/Cargo.toml hft-binance-depth'; do
  read -r manifest package <<<"$selection"
  cargo tree --manifest-path "$root/rust_hft/$manifest" -p "$package" \
    --locked --edges normal --prefix none >"$work/depth.tree"
  if grep -E '^(hft-engine |alpha-(domain|engine|onnx-evaluator|harness) |burn(-[a-z-]+)? |ort |hft-(research-ml|research-platform|research-materializer|execution-adapter-[a-z-]+) )' "$work/depth.tree"; then
    echo 'depth acquisition imports runtime engine, science or execution authority' >&2; exit 1
  fi
  if [[ $package == hft-collector ]] && grep -E '^(parquet |clickhouse |hft-(prepared-market-io|research-artifacts) )' "$work/depth.tree"; then
    echo 'live edge hft-collector must exclude Parquet, ClickHouse, and offline research materializer crates' >&2; exit 1
  fi
done
cargo tree --manifest-path "$root/rust_hft/data-pipelines/Cargo.toml" \
  -p hft-data --locked --edges normal --prefix none >"$work/data.tree"
if grep -E '^(burn|ort |hft-(collector|research-ml|execution-adapter-[a-z-]+) )' "$work/data.tree"; then
  echo 'data protocol library pulls acquisition, training or execution' >&2; exit 1
fi
for package in hft-research-artifacts hft-research-dispatch-io; do
  cargo tree --manifest-path "$root/rust_hft/shared/Cargo.toml" \
    -p "$package" --locked --edges normal --prefix none >"$work/worker.tree"
  if grep -E '^(alpha-(domain|engine|harness|onnx-evaluator) |burn(-[a-z-]+)? |ort |hft-(collector|backtest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/worker.tree"; then
    echo 'artifact/dispatch crate imports acquisition, CEX research, control, training or execution' >&2; exit 1
  fi
  if [[ $package == hft-research-artifacts ]] &&
    grep -E '^hft-research-dispatch-io ' "$work/worker.tree"; then
    echo 'artifact transport imports cluster operations' >&2; exit 1
  fi
done
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" \
  -p hft-strategy-probability-reversal --locked --edges normal --prefix none >"$work/probability.tree"
if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |ort |sqlx-|axum |reqwest |hft-(collector|research-manifest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/probability.tree"; then
  echo 'fixed probability strategy imports research manifest, science, control, transport or execution' >&2; exit 1
fi
cargo tree --manifest-path "$root/rust_hft/runtime/Cargo.toml" \
  -p hft-strategy-formula --locked --edges normal --prefix none >"$work/formula.tree"
if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |ort |sqlx-|axum |reqwest |hft-(collector|research-manifest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/formula.tree"; then
  echo 'formula strategy imports research manifest, science, control, transport or execution' >&2; exit 1
fi
ruby -I "$root/.github/scripts/vendor/tomlrb/lib" -rjson -rtomlrb - "$root" <<'RUBY'
root = ARGV.fetch(0)
registry = JSON.parse(File.read(File.join(root, 'rust_hft/workspaces.json')))
expected_rust_version = '1.98.1'
expected_lints = {
  'rust' => {
    'unsafe_op_in_unsafe_fn' => 'deny',
    'unfulfilled_lint_expectations' => 'warn'
  },
  'clippy' => {
    'undocumented_unsafe_blocks' => 'deny',
    'disallowed_methods' => 'deny',
    'too_many_arguments' => 'warn'
  }
}

checked_workspaces = 0
checked_members = 0
registry.fetch('workspaces').each do |entry|
  manifest_path = File.join(root, 'rust_hft', entry.fetch('manifest'))
  data = Tomlrb.parse(File.read(manifest_path))
  ws = data.fetch('workspace')
  actual_rv = ws.dig('package', 'rust-version')
  abort "#{entry['id']}: workspace.package.rust-version must be #{expected_rust_version}, got #{actual_rv.inspect}" unless actual_rv == expected_rust_version

  actual_lints = ws['lints']
  abort "#{entry['id']}: workspace.lints mismatch: expected #{expected_lints.inspect}, got #{actual_lints.inspect}" unless actual_lints == expected_lints

  checked_workspaces += 1
  ws.fetch('members').each do |member|
    member_manifest = File.expand_path(File.join(member, 'Cargo.toml'), File.dirname(manifest_path))
    mdata = Tomlrb.parse(File.read(member_manifest))
    abort "#{member_manifest}: missing [lints] workspace = true" unless mdata['lints'] == { 'workspace' => true }
    abort "#{member_manifest}: missing package.rust-version.workspace = true" unless mdata.dig('package', 'rust-version') == { 'workspace' => true }
    checked_members += 1
  end
end

abort "expected 5 workspaces, found #{checked_workspaces}" unless checked_workspaces == 5
puts "unified workspace lints and rust-version passed (#{checked_workspaces} workspaces, #{checked_members} members)"
RUBY
printf 'workspace ownership, scoped commands, feature rejection and thin closures passed\n'
