#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if (($#)); then
  echo 'usage: test-rust-workspaces.sh' >&2
  exit 2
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
# Legacy Rust CEX offline research workspace and bundled DuckDB are retired (Wave 4D).
for retired_cex_path in \
  rust_hft/alpha-harness \
  rust_hft/research-core/Cargo.toml \
  rust_hft/research-core/Cargo.lock \
  rust_hft/research-core/ml \
  rust_hft/research-core/materializer \
  rust_hft/research-core/search-kernel \
  rust_hft/research-core/agent-improvement \
  rust_hft/research-core/artifacts \
  rust_hft/research-core/dispatch-io \
  rust_hft/research-core/prepared-market-io \
  rust_hft/research-core/agent-contracts \
  rust_hft/research-core/platform \
  rust_hft/research-core/worker-contracts \
  rust_hft/research-core/worker-io \
  rust_hft/data-pipelines/cex-preparation \
  rust_hft/data-pipelines/core/src/market_columnar.rs \
  rust_hft/data-pipelines/core/src/market_events_v1.parquet-schema \
  rust_hft/native/libduckdb-sys \
  rust_hft/deployment/docker/Dockerfile.research \
  deployment/aliyun/research; do
  if [[ -e "$root/$retired_cex_path" ]]; then
    echo "retired Rust CEX research or DuckDB path must not exist: $retired_cex_path" >&2; exit 1
  fi
done
if jq -e '.workspaces[] | select(.id == "research" or .manifest == "research-core/Cargo.toml")' "$root/rust_hft/workspaces.json" >/dev/null; then
  echo 'retired research workspace must not appear in rust_hft/workspaces.json' >&2; exit 1
fi
if jq -e '.packages[] | select((.name | startswith("alpha-")) or .name == "libduckdb-sys" or .name == "duckdb" or .name == "hft-research-ml" or .name == "hft-research-materializer" or .name == "hft-search-kernel" or .name == "hft-research-agent-improvement" or .name == "hft-cex-research-worker" or .name == "hft-cex-search-driver" or .name == "hft-cex-data-preparation" or .name == "hft-research-artifacts" or .name == "hft-research-dispatch-io" or .name == "hft-prepared-market-io" or .name == "hft-research-agent-contracts" or .name == "hft-research-platform" or .name == "hft-research-worker-contracts" or .name == "hft-research-worker-io")' "$work/metadata.json" >/dev/null; then
  echo 'retired Rust CEX research, worker, platform, or DuckDB package must not appear in workspace metadata' >&2; exit 1
fi
# Wave 5: redundant sub-workspace manifests and lockfiles are consolidated into rust_hft/Cargo.{toml,lock}.
for retired_sub_ws in \
  rust_hft/shared/Cargo.toml \
  rust_hft/shared/Cargo.lock \
  rust_hft/data-pipelines/Cargo.toml \
  rust_hft/data-pipelines/Cargo.lock \
  rust_hft/runtime/Cargo.toml \
  rust_hft/runtime/Cargo.lock \
  rust_hft/research-core/platform/Cargo.lock; do
  if [[ -e "$root/$retired_sub_ws" ]]; then
    echo "retired sub-workspace manifest or lockfile must not exist (Wave 5): $retired_sub_ws" >&2; exit 1
  fi
done
if grep -Eq '^name = "(libduckdb-sys|duckdb|alpha-harness|alpha-store|alpha-engine|alpha-domain|hft-research-platform|hft-research-worker-contracts|hft-research-worker-io)"$' "$root/rust_hft/Cargo.lock"; then
  echo 'retired DuckDB, alpha-*, or research platform/worker package must not appear in rust_hft/Cargo.lock' >&2; exit 1
fi
# Legacy Binance depth book-sync crate, binance-md CLI, and binance-lob-archiver are retired (W1-PR2).
for retired_cex_collector_path in \
  rust_hft/market-core/binance-depth \
  rust_hft/tools/binance-md \
  rust_hft/tools/collector/src/bin/binance-lob-archiver.rs \
  rust_hft/tools/collector/src/archive_continuity.rs \
  rust_hft/tools/collector/src/lob_archiver.rs \
  rust_hft/tools/collector/src/research_inventory.rs \
  rust_hft/tools/collector/src/binance_spot_reference_collector.rs \
  rust_hft/tools/collector/src/source_catalog.rs; do
  if [[ -e "$root/$retired_cex_collector_path" ]]; then
    echo "retired Binance depth/md or CEX archiver path must not exist (W1-PR2): $retired_cex_collector_path" >&2; exit 1
  fi
done
if jq -e '.packages[] | select(.name == "hft-binance-depth" or .name == "hft-binance-md")' "$work/metadata.json" >/dev/null; then
  echo 'retired hft-binance-depth or hft-binance-md package must not appear in workspace metadata (W1-PR2)' >&2; exit 1
fi
if grep -Eq '^name = "(hft-binance-depth|hft-binance-md)"$' "$root/rust_hft/Cargo.lock"; then
  echo 'retired hft-binance-depth or hft-binance-md package must not appear in rust_hft/Cargo.lock (W1-PR2)' >&2; exit 1
fi
# Prometheus metrics crate and orphaned Prometheus/Grafana artifacts are retired (W2-PR2).
for retired_prometheus_path in \
  rust_hft/infra-services/core/metrics \
  rust_hft/config/prometheus_alerts.yaml \
  rust_hft/deployment/docker/prometheus; do
  if [[ -e "$root/$retired_prometheus_path" ]]; then
    echo "retired Prometheus or hft-infra-metrics path must not exist (W2-PR2): $retired_prometheus_path" >&2; exit 1
  fi
done
if jq -e '.packages[] | select(.name == "hft-infra-metrics")' "$work/metadata.json" >/dev/null; then
  echo 'retired hft-infra-metrics package must not appear in workspace metadata (W2-PR2)' >&2; exit 1
fi
if grep -Eq '^name = "(prometheus|protobuf|protobuf-support|hft-infra-metrics)"$' "$root/rust_hft/Cargo.lock"; then
  echo 'retired prometheus, protobuf, or hft-infra-metrics package must not appear in rust_hft/Cargo.lock (W2-PR2)' >&2; exit 1
fi
# Legacy spot backtest, cascading dead research/data crates, and parquet/arrow are retired (W3-PR5).
for retired_w3_path in \
  rust_hft/apps/backtest \
  rust_hft/research-core/cex-input \
  rust_hft/research-core/manifest \
  rust_hft/data-pipelines/core; do
  if [[ -e "$root/$retired_w3_path" ]]; then
    echo "retired backtest, research, or data-pipelines/core path must not exist (W3-PR5): $retired_w3_path" >&2; exit 1
  fi
done
if jq -e '.packages[] | select(.name == "hft-backtest" or .name == "hft-cex-research-input" or .name == "hft-research-manifest" or .name == "hft-data")' "$work/metadata.json" >/dev/null; then
  echo 'retired hft-backtest, hft-cex-research-input, hft-research-manifest, or hft-data package must not appear in workspace metadata (W3-PR5)' >&2; exit 1
fi
if grep -Eq '^name = "(hft-backtest|hft-cex-research-input|hft-research-manifest|hft-data|parquet|arrow-[a-z0-9-]+)"$' "$root/rust_hft/Cargo.lock"; then
  echo 'retired backtest/research/data crates or parquet/arrow must not appear in rust_hft/Cargo.lock (W3-PR5)' >&2; exit 1
fi
# RUSTSEC-2026-0387 hard security lock: never admit alloy-provider/consensus/contract/network/rpc-client
# or vulnerable k256 0.13 / crypto-bigint 0.5 into rust_hft/Cargo.lock (P2-2).
if grep -Eq '^name = "(alloy-provider|alloy-consensus|alloy-contract|alloy-network|alloy-rpc-client)"$' "$root/rust_hft/Cargo.lock"; then
  echo 'forbidden alloy-provider/consensus/contract/network/rpc-client package must not appear in rust_hft/Cargo.lock (RUSTSEC-2026-0387)' >&2; exit 1
fi
if awk '
  /^\[\[package\]\]/ { pkg=""; ver="" }
  /^name = "/ { pkg=$0; gsub(/^name = "|"$/, "", pkg) }
  /^version = "/ { ver=$0; gsub(/^version = "|"$/, "", ver) }
  pkg == "k256" && ver ~ /^0\.13\./ { found=1 }
  pkg == "crypto-bigint" && ver ~ /^0\.5\./ { found=1 }
  END { exit(found ? 0 : 1) }
' "$root/rust_hft/Cargo.lock"; then
  echo 'vulnerable k256 0.13.x or crypto-bigint 0.5.x must not appear in rust_hft/Cargo.lock (RUSTSEC-2026-0387)' >&2; exit 1
fi
MONDAY_CARGO_DRY_RUN=1 "$root/rust_hft/scripts/cargo-scoped.sh" check \
  -p hft-collector -p hft-governance-contracts -p hft-live --locked >"$work/plan.jsonl"
jq -se 'length==1 and all(.[]; index("--locked")!=null) and
  (.[0][3] | endswith("/rust_hft/Cargo.toml"))' "$work/plan.jsonl" >/dev/null
if "$root/rust_hft/scripts/cargo-scoped.sh" check -p missing-package --locked >"$work/rejected" 2>&1; then
  echo 'unknown owner was admitted' >&2; exit 1
fi
manifest="$root/rust_hft/Cargo.toml"
# Research platform and worker crates are retired under ADR-0006 (W1-PR1).
for retired_platform_path in \
  deployment/aliyun/research/foundation \
  rust_hft/research-core/platform \
  rust_hft/research-core/worker-contracts \
  rust_hft/research-core/worker-io; do
  if [[ -e "$root/$retired_platform_path" ]]; then
    echo "retired research platform or worker path must not exist: $retired_platform_path" >&2; exit 1
  fi
done
cargo tree --manifest-path "$manifest" \
  -p hft-fs-safety --locked --edges normal --prefix none >"$work/fs-safety.tree"
if grep -E '^(reqwest |zip |tokio |sqlx-|axum |clickhouse |redis |burn|ort )' "$work/fs-safety.tree"; then
  echo 'hft-fs-safety must remain zero-network and zero-async' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" \
  -p hft-model-runtime --locked --edges normal --prefix none >"$work/model-runtime.tree"
if grep -E '^(hft-research-manifest |chrono |reqwest |tokio |burn|ort |sqlx-|axum |clickhouse |redis )' "$work/model-runtime.tree"; then
  echo 'hft-model-runtime must remain a pure inference runtime without research manifest schemas' >&2; exit 1
fi
for features in formula-strategy,binance full; do
  cargo tree --manifest-path "$manifest" -p hft-live \
    --no-default-features --features "$features" --locked --edges normal --prefix none >"$work/live.tree"
  if grep -E '^(alpha-(domain|engine|store|onnx-evaluator|harness) |burn(-[a-z-]+)? |duckdb |libduckdb-sys |sqlx-|hft-(collector|foundry-seam|research-manifest|research-platform|research-ml) )' "$work/live.tree"; then
    echo 'live imports research manifest, foundry seam, control, duckdb, sqlx, evaluation or training' >&2; exit 1
  fi
done
# Production Dockerfile.trading profile and default hft-runtime must stay free of research manifest, foundry seam, external DB clients, EVM chain feed, and Bybit private execution.
cargo tree --manifest-path "$manifest" -p hft-live \
  --locked --edges normal --prefix none >"$work/live-default.tree"
if grep -E '^(hft-(foundry-seam|evm-chain-feed|research-manifest|execution-adapter-bybit) |alloy-primitives |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|prometheus |parquet |arrow-[a-z0-9-]+ )' "$work/live-default.tree"; then
  echo 'default CEX hft-live profile imports foundry seam, evm-chain-feed, alloy, external DB, prometheus, or parquet crates' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-live \
  --features grpc,polymarket,bybit-data,gbdt-wick-strategy --locked --edges normal --prefix none >"$work/live-prod.tree"
if grep -E '^(hft-(foundry-seam|evm-chain-feed|research-manifest|execution-adapter-bybit) |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|alpha-(domain|engine|store|onnx-evaluator|harness) |burn(-[a-z-]+)? |hft-(collector|research-platform|research-ml) )' "$work/live-prod.tree"; then
  echo 'production hft-live profile imports foundry seam, evm-chain-feed, research manifest, Bybit execution adapter, ClickHouse, Redis, DuckDB, SQLx, or research stacks' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-evm-chain-feed \
  --locked --edges normal --prefix none >"$work/evm-chain-feed.tree"
if grep -E '^(alloy-(provider|consensus|contract|network|rpc-client) |hft-(foundry-seam|live|execution-adapter-[a-z-]+) |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|prometheus |parquet |arrow-[a-z0-9-]+ )' "$work/evm-chain-feed.tree"; then
  echo 'hft-evm-chain-feed imports forbidden alloy-provider/consensus/contract/network, foundry seam, live, execution adapter, DB, prometheus, or parquet crates' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-live \
  --no-default-features --features grpc,polymarket,bybit-data,gbdt-wick-strategy --locked --edges normal --prefix none >"$work/live-prod-nodefault.tree"
if grep -E '^(hft-(foundry-seam|research-manifest|execution-adapter-bybit) |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|alpha-(domain|engine|store|onnx-evaluator|harness) |burn(-[a-z-]+)? |hft-(collector|research-platform|research-ml) )' "$work/live-prod-nodefault.tree"; then
  echo 'no-default production hft-live profile imports foundry seam, research manifest, Bybit execution adapter, ClickHouse, Redis, DuckDB, SQLx, or research stacks' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-runtime \
  --locked --edges normal --prefix none >"$work/runtime-default.tree"
if grep -E '^(hft-(foundry-seam|research-manifest) |clickhouse |redis |duckdb |libduckdb-sys |sqlx-)' "$work/runtime-default.tree"; then
  echo 'default hft-runtime imports foundry seam, research manifest, ClickHouse, Redis, DuckDB, or SQLx' >&2; exit 1
fi
# ADR-0005 & §7.3: no workspace crate may ever depend on hft-foundry-seam (strict leaf-only),
# and hft-foundry-seam must remain strictly external (zero engine/execution adapters).
if jq -e '.packages[] | select(.dependencies[]?.name == "hft-foundry-seam")' "$work/metadata.json" >/dev/null; then
  echo 'hft-foundry-seam must remain strictly leaf-only with zero workspace dependents (ADR-0005)' >&2; exit 1
fi
for hotpath_pkg in \
  hft-account-ledger \
  hft-engine \
  hft-runtime \
  hft-risk \
  hft-oms-core \
  hft-portfolio-core \
  hft-execution \
  hft-strategy-formula \
  hft-strategy-gbdt-wick \
  hft-strategy-probability-reversal; do
  cargo tree --manifest-path "$manifest" -p "$hotpath_pkg" \
    --locked --edges normal --prefix none >"$work/hotpath-${hotpath_pkg}.tree"
  if grep -E '^hft-foundry-seam ' "$work/hotpath-${hotpath_pkg}.tree"; then
    echo "live hot-path crate $hotpath_pkg must never depend on hft-foundry-seam (ADR-0005)" >&2; exit 1
  fi
done
# W3-PR2 / ADR-0005 / §7.3: hft-account-ledger must stay 100% pure in-process with zero Foundry,
# governance contracts, HTTP, async runtime, DB, chrono, prometheus, or parquet dependencies.
if grep -E '^(hft-(foundry-seam|governance-contracts|collector|research-[a-z-]+|execution-adapter-[a-z-]+) |reqwest |tokio |sqlx-|axum |clickhouse |redis |chrono |prometheus |parquet |arrow-[a-z0-9-]+ |duckdb |libduckdb-sys )' "$work/hotpath-hft-account-ledger.tree"; then
  echo 'hft-account-ledger must remain 100% pure in-process without Foundry, governance contracts, HTTP, async, DB, chrono, prometheus, or parquet dependencies (ADR-0005)' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-foundry-seam \
  --locked --edges normal --prefix none >"$work/foundry-seam.tree"
if grep -E '^(hft-(live|engine|runtime|execution|execution-adapter-[a-z-]+) |alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? )' "$work/foundry-seam.tree"; then
  echo 'hft-foundry-seam must remain strictly external to hft-live, engine, execution adapters, and alpha-harness' >&2; exit 1
fi
# Read-only Shadow MEV searcher must stay strictly leaf-only with zero live hot-path, execution, or DB dependencies.
if jq -e '.packages[] | select(.dependencies[]?.name == "hft-mev-searcher")' "$work/metadata.json" >/dev/null; then
  echo 'hft-mev-searcher must remain strictly leaf-only with zero workspace dependents' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-mev-searcher \
  --locked --edges normal --prefix none >"$work/mev-searcher.tree"
if grep -E '^(alloy-(provider|consensus|contract|network|rpc-client) |hft-(live|engine|runtime|execution|foundry-seam|execution-adapter-[a-z-]+) |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|prometheus |parquet |arrow-[a-z0-9-]+ )' "$work/mev-searcher.tree"; then
  echo 'hft-mev-searcher imports forbidden live, execution, foundry-seam, alloy-provider, or DB crates' >&2; exit 1
fi
# Standalone Rust Deep Wick LiveSmall runtime must remain leaf-only and exclude foundry-seam, DB, and research stacks.
if jq -e '.packages[] | select(.dependencies[]?.name == "hft-deep-wick-live")' "$work/metadata.json" >/dev/null; then
  echo 'hft-deep-wick-live must remain strictly leaf-only with zero workspace dependents' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-deep-wick-live \
  --locked --edges normal --prefix none >"$work/deep-wick-live.tree"
if grep -E '^(hft-(foundry-seam|live|collector|research-[a-z-]+) |alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |clickhouse |redis |duckdb |libduckdb-sys |sqlx-|prometheus |parquet |arrow-[a-z0-9-]+ )' "$work/deep-wick-live.tree"; then
  echo 'hft-deep-wick-live imports forbidden foundry-seam, DB, parquet, or research crates' >&2; exit 1
fi
# Live edge acquisition must not compile the order-loop engine, execution adapters, or retired depth/research crates.
if jq -e '.packages[] | select(.name == "hft-collector") | .dependencies[]? | select(.name == "hft-binance-depth" or .name == "hft-research-manifest" or .name == "hft-cex-research-input" or .name == "hft-data")' "$work/metadata.json" >/dev/null; then
  echo 'hft-collector must not declare direct dependencies on hft-binance-depth, hft-research-manifest, hft-cex-research-input, or hft-data' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" -p hft-collector \
  --locked --edges normal --prefix none >"$work/depth.tree"
if grep -E '^(hft-live |hft-engine |alpha-(domain|engine|onnx-evaluator|harness) |burn(-[a-z-]+)? |ort |duckdb |libduckdb-sys |hft-(binance-depth|cex-research-input|research-ml|research-platform|research-materializer|execution-adapter-[a-z-]+) )' "$work/depth.tree"; then
  echo 'live edge hft-collector imports runtime engine, retired depth/CEX-input crates, science, or execution authority' >&2; exit 1
fi
if grep -E '^(parquet |clickhouse |duckdb |libduckdb-sys |hft-(live|prepared-market-io|research-artifacts) )' "$work/depth.tree"; then
  echo 'live edge hft-collector must exclude Parquet, ClickHouse, DuckDB, hft-live, and offline research materializer crates' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" \
  -p hft-strategy-probability-reversal --locked --edges normal --prefix none >"$work/probability.tree"
if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |ort |sqlx-|axum |reqwest |hft-(collector|research-manifest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/probability.tree"; then
  echo 'fixed probability strategy imports research manifest, science, control, transport or execution' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" \
  -p hft-strategy-formula --locked --edges normal --prefix none >"$work/formula.tree"
if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |ort |sqlx-|axum |reqwest |hft-(collector|research-manifest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/formula.tree"; then
  echo 'formula strategy imports research manifest, science, control, transport or execution' >&2; exit 1
fi
cargo tree --manifest-path "$manifest" \
  -p hft-strategy-gbdt-wick --locked --edges normal --prefix none >"$work/gbdt-wick.tree"
if grep -E '^(alpha-(domain|engine|harness|store|onnx-evaluator) |burn(-[a-z-]+)? |ort |sqlx-|axum |reqwest |tokio |chrono |clickhouse |redis |duckdb |libduckdb-sys |hft-(collector|foundry-seam|research-manifest|research-platform|research-ml|execution-adapter-[a-z-]+) )' "$work/gbdt-wick.tree"; then
  echo 'gbdt_wick strategy imports forbidden research, transport, async, database, or execution crates' >&2; exit 1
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

abort "expected 1 workspace, found #{checked_workspaces}" unless checked_workspaces == 1
puts "unified workspace lints and rust-version passed (#{checked_workspaces} workspace, #{checked_members} members)"
RUBY
printf 'workspace ownership, scoped commands, feature rejection and thin closures passed\n'
