# Monday Rust Architecture

## Trust Domains

[ADR-0007](../docs/architecture/ADR-0007-trading-ownership.md) defines who may
change each state and how to verify the Strategy B migration. Governance runs
outside the trading loop.

```mermaid
flowchart TB
    subgraph Foundry["MDN Foundry / MondayV2"]
        REG["Research plans and model registry"]
        GOV["Validation, allocation, approval and desired state"]
        OBS["Observed state and receipts"]
        REG --> GOV
    end
    PY["Python research and training"]
    REG -->|"approved scope via research controller"| PY
    PY -->|"frozen candidate and evidence"| REG

    subgraph Host["Monday host / cold path"]
        SIGN["Authorized offline signer"]
        EXEC["monday-executor"]
        EVID["Independent host readback and durable receipts"]
    end
    GOV -->|"executor pulls intent and checks evidence"| EXEC
    EXEC -->|"allowlisted host operation"| RV
    SIGN -->|"signed envelope binding the bundle hash"| RV

    subgraph Runtime["Rust runtime"]
        RV["hft-live admission"]
        MD["Market data and books"]
        ST["Features, frozen inference and strategy"]
        RK["Hard risk, OMS and AccountLedger"]
        EX["Mode-specific execution"]
        RV --> MD --> ST --> RK --> EX
        EX -->|"execution events"| RK
    end
    RV -.->|"activation attribution"| EVID
    EX -.->|"asynchronous observations"| EVID
    EVID -->|"cold feedback"| OBS
```

| Domain | Owns | Must exclude |
| --- | --- | --- |
| MDN Foundry | MondayV2 objects, permissions, lifecycle decisions, registry and observed projections | Signing keys, venue commands, runtime overrides |
| Python research | Exploration, training, evaluation and candidate export | Self-promotion, trading credentials, execution adapters |
| Monday host | Offline signing, intent verification, bounded commands, independent readback and receipt delivery | Direct order submission through the Foundry seam |
| Live acquisition | Market streams, account and reference archives, Polymarket tapes (`tools/collector`) | Order-loop engine, execution adapters, Parquet, ClickHouse, DuckDB |
| Rust runtime | Trusted policy, nonce and audit state, trading decisions, risk, execution and reconciliation | Synchronous Foundry or Python calls, research crates, databases, unverified artifacts |

## Workspace & Packages

The Rust crates live in one unified Cargo workspace (`rust_hft/Cargo.toml`,
registered as `core` in `rust_hft/workspaces.json`), sharing one `rust_hft/Cargo.lock`,
Rust 1.98.1, resolver 2, unified `[workspace.lints]`, and `rust_hft/clippy.toml`.

- `market-core/*` (`core`, `ports`, `snapshot`, `integration`, `engine`, `runtime`): domain types, actor engine, and system assembly. The live quote/depth/recovery contract is in [`docs/architecture/MARKET_DATA_HOT_PATH.md`](docs/architecture/MARKET_DATA_HOT_PATH.md).
- `shared/*` (`config`, `instrument`, `fs-safety`, `model-runtime`, `polymarket-tape`): configuration, instrument metadata, zero-network atomic filesystem helpers, pure deterministic model inference, and Polymarket tape contracts.
- `governance-contracts`: signed deployment envelopes, `monday.runtime_bundle.v1`, and signed runtime attribution contracts.
- `data-pipelines/*` (`adapters-common`, `adapters/*`): venue market-data helpers and concrete adapters for Binance, Binance Prediction, Bitget, Bybit, Polymarket, and Mock.
- `strategy-framework/strategies/*` (`formula`, `gbdt_wick`, `probability_reversal`) own strategy decisions. Strategy B uses the `gbdt_wick` core.
- `risk-control/*` (`account-ledger`, `oms-core`, `portfolio-core`, `risk`) owns risk checks, OMS, portfolio accounting and reconciliation policy.
- `execution-gateway/*` (`execution`, `adapters/*`): venue execution interfaces and concrete adapters for Binance, Binance Prediction, Bitget, Bybit, and Polymarket.
- `infra-services/core/*` (`grpc-server`, `secrets`): operator gRPC server and tracked-secrets contract tests (lock-free loopback telemetry lives in `hft-engine` and `hft-live`).
- `apps/live`: signed runtime entrypoint (`hft-live`); deterministic offline replay runs through production `Engine` + `SimulatedExecutionClient`.
- `tools/*` (`collector`, `foundry-seam`): live acquisition daemons (`polymarket-market-recorder`, `polymarket-raw-ops`, Binance USD-M reference and Polymarket history contracts, and retained fee/account/options archivers) and the strict leaf Foundry seam (`monday-export-manifests`, `monday-executor`, `monday-bundle-sign`).
- `research-core/factor-dsl`: factor ASTs.

Legacy workspaces and subsystems (`prediction-markets`, `alpha-harness`,
`research-core/Cargo.toml`, `research-core/{platform,worker-contracts,worker-io}`,
`native/libduckdb-sys`, `hft-ontology-schema`, the paused PG/CH research control
plane, `market-core/binance-depth`, `tools/binance-md`,
`binance-lob-archiver`, `infra-services/core/metrics` / `prometheus`, and
`apps/backtest` + `research-core/{cex-input,manifest}` + `data-pipelines/core` /
`parquet`) are retired.

## Frozen Supervised Inference

`shared/model-runtime` owns pure deterministic inference arithmetic (LightGBM,
Ridge, CART and portable Burnpack MLP) with zero network, async, or research-manifest
dependencies. `research-core/factor-dsl` binds ordered factor ASTs, orientation,
observation clock, instrument, and costs. Unsupported runtime features and
invalid parameters fail closed during validation.

The `FrozenModel` runtime configuration runs inside the canonical Formula
strategy actor, clock, causal history, sizing, intent, and risk paths.
Disconnects reset history and hysteresis. `DeploymentIntake` fail-closed rejects
historical `RuntimeArtifact::Onnx` bundles (retired in `#1451`).

## Multi-Venue Modules

Monday is one trading system. Venue variation lives behind `hft-ports::MarketStream`
and `hft-ports::ExecutionClient`, with one adapter per exchange. Binance, Bybit,
Bitget, Polymarket, and Binance Prediction share the same runtime-owned risk,
OMS, reconciliation, cancellation, and execution authority.

Live Polymarket market-tape recording runs in canonical `hft-collector`
(`polymarket-market-recorder`). Offline prediction and CEX research run in
Python/PyTorch ([ADR-0006](../docs/architecture/ADR-0006-python-allowed.md)) and
MDN Foundry ([ADR-0005](../docs/architecture/ADR-0005-foundry-ontology.md)).

## Deployment Safety

`hft-live` verifies current config/risk hashes, account, venue, instruments,
intent types, limits, validity window, Ed25519 envelope signature, runtime-owned
approval evidence, and durable nonce before activation. The order is
pre-activation audit fsync, nonce reservation/fsync, runtime construction, then
signed activation attribution.

Paper forces simulated paper execution. Shadow uses simulated execution and
emits Shadow-scoped attribution. `LiveSmall` remains disabled until real-venue
acceptance tests prove reconciliation, reduce-only exit, order-size, and
slippage gates. Runtime accounting uses exact decimals (`rust_decimal`); unknown
balance, position, open-order, sequence, or reconciliation state halts live
execution.

## Build & Isolation Discipline

Use the unified manifest `rust_hft/Cargo.toml` (or `rust_hft/scripts/cargo-scoped.sh`)
for scoped package checks:

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p <crate>
cargo clippy --manifest-path rust_hft/Cargo.toml --locked -p <crate> --all-targets -- -D warnings
```

Run `bash .github/scripts/test-rust-workspaces.sh` and
`bash .github/scripts/check-structural-ratchets.sh` after any dependency or
workspace-graph change. They mechanically enforce:

- `hft-live` and `hft-runtime` exclude `hft-foundry-seam`, ClickHouse, Redis, DuckDB, SQLx, and research crates.
- `hft-foundry-seam` has zero workspace reverse dependencies and excludes the live engine and execution adapters.
- `hft-collector` excludes Parquet, ClickHouse, DuckDB, `hft-live`, and execution adapters.
- Wall-clock methods (`SystemTime::now`, `Utc::now`, `Local::now`) are denied by `rust_hft/clippy.toml` outside explicit boundary `#[expect]` sites.
- Zero `#[allow(clippy::too_many_arguments)]` across the workspace.
