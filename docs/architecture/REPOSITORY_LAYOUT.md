# Monday Repository Layout

## Rule

Monday is one multi-venue trading system. Directories follow the module that owns
an interface, not an exchange brand, deployment host, or temporary project name.

## Canonical roots

| Path | Owns | Must not own |
| --- | --- | --- |
| `rust_hft/market-core` | Shared market, depth sequencing, engine, ports, snapshot, integration, and runtime interfaces | Venue authentication or wire formats |
| `rust_hft/shared` | Pure config, instrument, filesystem safety (`hft-fs-safety`), deterministic model inference (`hft-model-runtime`), and Polymarket tape contracts | Network, database, or execution dependencies |
| `rust_hft/governance-contracts` | Signed `monday.runtime_bundle.v1`, deployment envelopes, and runtime attribution contracts | Market connectivity or execution adapters |
| `rust_hft/data-pipelines` | Market-data protocols and concrete venue data Adapters | Orders or account mutation |
| `rust_hft/strategy-framework` | Deterministic strategies (`formula`, `probability_reversal`) and typed intent production | Direct venue calls |
| `rust_hft/risk-control` | Risk checks, OMS, portfolio truth, and reconciliation policy | Research or LLM decisions |
| `rust_hft/execution-gateway` | Venue execution interfaces and concrete execution Adapters | Research evaluation |
| `rust_hft/infra-services` | gRPC control server and tracked-secrets contract tests | Trading strategy or research state |
| `rust_hft/apps` | Operator entrypoint (`hft-live`) | Duplicated domain implementations |
| `rust_hft/tools` | Live edge acquisition (`hft-collector`) and the external Foundry seam (`hft-foundry-seam`) | Live order-loop engine or execution adapters |
| `rust_hft/research-core` | Factor DSL (`factor-dsl`) | Legacy offline search, backtest inputs/manifests, DuckDB, worker wire crates, or PG/CH/release-tool orchestration |
| `rust_hft/deployment` | Venue-neutral runtime Dockerfiles and release packaging | Provider-specific host inventory or cloud credentials |
| `python/xs_multi_alpha` | Standalone ADR-0006 daily cross-sectional multi-alpha Shadow / gated `LiveSmall` runtime (`runner.py`, `RiskGuard`, `ShadowBroker`, `BybitV5LiveSmallBroker`) | Bypassing `RiskGuard` or signed envelopes, importing `hft-foundry-seam` or Rust hot-path crates, or committing secrets |
| `deployment/aliyun` | ECS, OSS, systemd, release, and health-control assets | Trading decisions or research models |
| `docs/architecture` | Current architecture and ownership contracts | Generated reports or abandoned plans |
| `docs/reports` | Dated evaluation and operational evidence | Canonical interfaces |

## Retired trees

The following legacy trees are permanently retired and guarded by CI:

- `products/ploy` and `rust_hft/prediction-markets` (Wave 2C): live Polymarket
  market-tape recording runs in canonical `hft-collector` (`polymarket-market-recorder`),
  and Polymarket connectivity uses Monday's canonical data and execution adapters.
- `rust_hft/shared/ontology-schema` (`hft-ontology-schema`, ADR-0005): MDN Foundry
  (`proerror77/monday-foundry-solution`) is Monday's sole Ontology engine.
- Paused PG/CH research platform services (`research-orchestrator`, `researchctl`,
  `research-prepare`, `research-session`, `research-artifact-gateway`,
  `research-release-capability-broker`, SQL migrations, and foundation templates, Wave 4B).
- Legacy Rust CEX offline research workspace (`rust_hft/alpha-harness`,
  `rust_hft/research-core/Cargo.toml`, `ml`, `materializer`, `search-kernel`,
  `agent-improvement`, `artifacts`, `dispatch-io`, `prepared-market-io`,
  `agent-contracts`, `data-pipelines/cex-preparation`, `deployment/aliyun/research`,
  `Dockerfile.research`) and bundled DuckDB (`rust_hft/native/libduckdb-sys`, Wave 4D).
- Redundant sub-workspace manifests and lockfiles (`shared/Cargo.{toml,lock}`,
  `data-pipelines/Cargo.{toml,lock}`, `runtime/Cargo.{toml,lock}`,
  `research-core/platform/Cargo.lock`, Wave 5).
- Stateless research release tools and worker wire crates (`rust_hft/research-core/platform`,
  `rust_hft/research-core/worker-contracts`, `rust_hft/research-core/worker-io`) and unused
  columnar parquet scaffold (`rust_hft/data-pipelines/core/src/market_columnar.rs`, W1-PR1).
- Legacy Binance depth book-sync crate (`rust_hft/market-core/binance-depth`),
  `rust_hft/tools/binance-md`, `binance-lob-archiver`, and dead CEX collector
  library modules (`archive_continuity`, `lob_archiver`, `research_inventory`,
  `binance_spot_reference_collector`, `source_catalog`) (W1-PR2).
- Legacy Prometheus metrics crate (`rust_hft/infra-services/core/metrics`,
  `hft-infra-metrics`), `prometheus`/`protobuf` lockfile deps, and orphaned
  Prometheus/Grafana Docker and alert configs (W2-PR2): replaced by unconditional
  lock-free `EngineTelemetry` and zero-dep loopback HTTP/1.1 probes in `hft-live`.
- Legacy spot backtest (`rust_hft/apps/backtest`, `hft-backtest`) and cascading
  dead research/data crates (`rust_hft/research-core/cex-input`,
  `rust_hft/research-core/manifest`, `rust_hft/data-pipelines/core`) plus
  `parquet` lockfile deps (W3-PR5): offline replay is converged on production
  `Engine` + `SimulatedExecutionClient`, and the live Binance USD-M reference
  and Polymarket history modules live directly in `hft-collector`.

## Placement decision

Before creating a directory, answer these questions in order:

1. Does it implement an existing market-data or execution interface for one
   exchange? Put it beside the other Adapters at that seam.
2. Is it reusable market, order, risk, or strategy behavior? Put it in the
   canonical core module that owns that interface.
3. Is it a cloud/runtime asset? Put it under `deployment/aliyun` or the owning
   runtime's `deployment` directory.
4. Is it generated, cached, downloaded, or local agent state? Ignore it; do not
   create a new tracked root.

Do not create root-level `common`, `shared`, `utils`, `misc`, `new`, or
exchange-branded product trees. A new root requires an architecture change that
names its interface, callers, invariants, failure modes, and owner.

## Cargo build boundaries

`rust_hft/workspaces.json` registers one unified Cargo workspace (`core` ->
`rust_hft/Cargo.toml`) owning all 38 Rust crates, one `rust_hft/Cargo.lock`,
Rust 1.98.1 (`rust-version.workspace = true`), resolver 2, unified
`[workspace.lints]`, and `rust_hft/clippy.toml` wall-clock bans.

Use `cargo ... --manifest-path rust_hft/Cargo.toml -p <crate> --locked` or
`rust_hft/scripts/cargo-scoped.sh` for package-scoped checks. Every isolation
boundary is enforced mechanically on per-package `cargo tree` graphs in
`.github/scripts/test-rust-workspaces.sh`:

| Boundary | Mechanical invariant |
| --- | --- |
| `hft-live` (production `grpc,polymarket`, `formula-strategy,binance`, `full`) | Excludes `hft-foundry-seam`, `hft-research-manifest`, `hft-research-platform`, `hft-collector`, `clickhouse`, `redis`, `duckdb`, `libduckdb-sys`, `sqlx-*`, `alpha-*`, and `burn*` |
| `hft-runtime` (default) | Excludes `hft-foundry-seam`, `hft-research-manifest`, `clickhouse`, `redis`, `duckdb`, `libduckdb-sys`, and `sqlx-*` |
| Live hot-path crates (`hft-engine`, `hft-runtime`, `hft-risk`, `hft-oms-core`, `hft-portfolio-core`, `hft-execution`, `hft-strategy-*`) | Never depend on `hft-foundry-seam` (ADR-0005) |
| `hft-foundry-seam` (`monday-export-manifests`, `monday-executor`, `monday-bundle-sign`) | Strict leaf crate with zero workspace dependents; excludes `hft-live`, `hft-engine`, `hft-runtime`, `hft-execution`, and all execution adapters |
| `hft-collector` (live edge acquisition) | Excludes `parquet`, `clickhouse`, `duckdb`, `libduckdb-sys`, `hft-live`, `hft-engine`, `hft-research-platform`, and execution adapters |
| `hft-fs-safety` | Zero network, zero async (`reqwest`, `tokio`, `sqlx-*`, `axum`, `clickhouse`, `redis` excluded) |
| `hft-model-runtime` | Pure inference runtime without `hft-research-manifest`, `chrono`, network, or database crates |
| Structural ratchets (`.github/scripts/check-structural-ratchets.sh`) | `0` `#[allow(clippy::too_many_arguments)]` across the entire workspace; bans comment banners and commented-out `use` lines; verifies `rust_hft/clippy.toml` wall-clock bans |

### Market data and execution selection

Venue ownership does not combine quote transport with account mutation.
`hft-live` exposes separate `*-data` and `*-execution` features for Binance,
Binance Prediction, Bitget, Bybit, and Polymarket adapters. Build with
`--no-default-features` when selecting a single function; defaults include
Bitget execution.

| Function | Interface | Required behavior |
| --- | --- | --- |
| Quotes and depth | `hft-ports::MarketStream` | Data-only builds exclude concrete execution adapters; `quotes_only` prevents execution workers |
| Venue orders and account reports | `hft-ports::ExecutionClient` | Execution-only registration does not require the same venue's data adapter; canonical fresh quote and account checks still apply |
| Risk, OMS and reconciliation | `risk-control` and `hft-engine` | Every accepted intent uses the shared order envelope and account authority |

An execution feature only includes an implementation. Signed admission,
runtime-owned policy, and Paper/Shadow/Live gates determine its authority.

## Runtime strategy handoff

`rust_hft/governance-contracts` owns the fixed `monday.runtime_bundle.v1`
artifact and signed runtime attribution schema. `hft-foundry-seam` bridges
Monday Ontology V2 (`proerror77/monday-foundry-solution`) and ADR-0006 Python
research workflows to Monday via three external binaries:

- `monday-export-manifests`: exports content-addressed data/manifest metadata.
- `monday-executor`: executes bounded host-side deployment/replay actions via signed contracts.
- `monday-bundle-sign`: signs `monday.runtime_bundle.v1` handoff envelopes.

`hft-live` consumes only signed `monday.runtime_bundle.v1` payloads (Formula,
`ProbabilityReversal`, and `FrozenModel`); it fail-closed rejects historical
`RuntimeArtifact::Onnx` tags (retired in `#1451`) and never imports Foundry,
ClickHouse, Redis, DuckDB, or research tools.

## Enforced invariants

- `products/ploy`, `rust_hft/prediction-markets`, `rust_hft/alpha-harness`,
  `rust_hft/research-core/Cargo.toml`, `rust_hft/native/libduckdb-sys`,
  `rust_hft/infra-services/core/metrics`, `rust_hft/apps/backtest`,
  `rust_hft/research-core/cex-input`, `rust_hft/research-core/manifest`,
  `rust_hft/data-pipelines/core`, and `deployment/aliyun/research` must not exist.
- Monday owns both Polymarket market-data and execution Adapters.
- Research and Foundry have no direct order, wallet, cancel, or reconciliation path.
- Only `rust_hft/risk-control` and `rust_hft/execution-gateway` own Rust live account mutation; standalone ADR-0006 Python runtimes (`python/xs_multi_alpha`) default to `Shadow` and fail closed unless activated with an unexpired signed `LiveSmall` envelope and `RiskGuard` limits.
