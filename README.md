# Monday — Governed Quant Research & Trading System

Multi-venue system for governed market-data acquisition, immutable replay, quantitative research, strategy governance, and deterministic Paper/Shadow execution. The research plane may acquire governed data, propose and evaluate candidates, learn from failures, and prepare signed deployments. Deterministic runtime code alone owns market connectivity, risk, OMS, reconciliation, cancellation, and execution.

## Production Boundary

This repository is locally production-gated for governed research plus signed **Paper** and **Shadow** activation. It is not approved for real-money autonomous trading. `LiveSmall` runtime activation remains fail-closed until real-venue reconciliation, reduce-only exit, order-size, and slippage acceptance tests are complete.

## Research & Ontology Boundary

Legacy offline Rust research workspaces (`rust_hft/prediction-markets`,
`rust_hft/alpha-harness`, `rust_hft/research-core/Cargo.toml`), bundled DuckDB
(`libduckdb-sys`), the paused PG/CH control-plane platform, and the legacy spot
replay stack (`rust_hft/apps/backtest`, `rust_hft/research-core/{cex-input,manifest}`,
`rust_hft/data-pipelines/core`, `parquet`) are retired.
MDN Foundry installs `MondayV3` from [the solution repository](https://github.com/proerror77/monday-foundry-solution/tree/main/solution-v3) ([ADR-0005](docs/architecture/ADR-0005-foundry-ontology.md))
and offline research uses Python/Rust workflows ([ADR-0006](docs/architecture/ADR-0006-python-allowed.md)).
Monday connects across that boundary strictly through the external leaf crate
`hft-foundry-seam` (`monday-export-manifests`, `monday-executor`,
`monday-bundle-sign`) and deterministic `Engine` + `SimulatedExecutionClient` replay.

Cargo builds use one unified core workspace (`rust_hft/Cargo.toml` + `rust_hft/Cargo.lock`,
38 crates, Rust 1.98.1), registered as `core` in the
[workspace registry](rust_hft/workspaces.json). Crate isolation and hot-path
boundaries are enforced mechanically on per-package dependency trees by
[test-rust-workspaces.sh](.github/scripts/test-rust-workspaces.sh). See the
[repository layout](docs/architecture/REPOSITORY_LAYOUT.md) for boundaries.

## Two-Repo §7.3 Architecture Boundary

Monday splits latency-sensitive execution from latency-insensitive governance across two repositories ([ADR-0005](docs/architecture/ADR-0005-foundry-ontology.md), [two-repo architecture](https://github.com/proerror77/monday-foundry-solution/blob/main/ARCHITECTURE.md)). Foundry never enters the trading hot path, signs bundles or orders, mutates live risk limits, or reads raw holdout rows.

| Layer | `proerror77/monday` (Hot Path & Host Seam) | `proerror77/monday-foundry-solution` (Cold Control Plane) |
| --- | --- | --- |
| **Latency & runtime** | Sub-millisecond to seconds; pure Rust `hft-live` with zero Foundry runtime dependency | Minutes to weeks; `MondayV3` Ontology (`3.11.0+`) on GCP MDN Foundry (`monday-control-plane-gcp`, `:4780`, [ADR-0008](docs/architecture/ADR-0008-gcp-control-plane-topology.md)) |
| **Market data & inference** | Multi-venue market data adapters, deterministic `Engine` + `SimulatedExecutionClient` replay, frozen model inference (`hft-model-runtime`, `hft-strategy-gbdt-wick`) | Offline RSI `research-pipeline/`, `Study -> ResearchPlanVersion -> ComputeLease`, `LearningDirective`, holdout markings |
| **Risk authority** | Millisecond in-process hard risk (`risk-control`, `oms-core`, `portfolio-core`): pre-trade, sentinel, circuit breakers (`cb_moderate`), stops, slippage bounds | Cold governance mirrors only (`RiskPolicy`, `RiskAssessment`, four-eyes `RiskApproval`, `PromotionDecision`); never mutates live limits |
| **Deployment & seam** | Offline Ed25519 signing (`monday-bundle-sign`), pull-mode host executor (`monday-executor`), manifest export (`monday-export-manifests`) in [tools/foundry-seam](rust_hft/tools/foundry-seam) | Desired-state intent (`TradingMandate`), single-source-of-truth [cold contract schemas](https://github.com/proerror77/monday-foundry-solution/tree/main/contracts), and verified `ExecutionReceipt` intake |

[`monday-export-manifests`](rust_hft/tools/foundry-seam/README.md) writes `monday-foundry-seam/v3`. Wave 2B tracks the separate migration of `monday-foundry-solution/lib/seam-index.mjs` from v1 to v3.

The cold contracts (`monday.runtime_bundle.v1`, `monday-execution-receipt/v2` + read-only `v1`, `monday.execution_quality_rollup.v1` / `monday.account_ledger_projection.v1`, `monday.protected_window_boundary.v1`) and `strategy_b_v2_rust_parity_spec.json` live in [`monday-foundry-solution/contracts`](https://github.com/proerror77/monday-foundry-solution/tree/main/contracts). [rust_hft/tools/foundry-seam/](rust_hft/tools/foundry-seam) and [rust_hft/governance-contracts/](rust_hft/governance-contracts) implement the Rust side of these cold contracts while keeping `hft-live` strictly isolated ([ADR-0005](docs/architecture/ADR-0005-foundry-ontology.md)).

## Capability Truth

| Capability | State | Boundary |
| --- | --- | --- |
| Binance closed-candle OHLCV v2 Data Missions | `governed` | Content-addressed trace, immutable DuckDB registry, point-in-time and quality checks |
| Binance W3W Prediction order adapter | `implemented, activation disabled` | Official SDK wallet verification, quote/place/cancel, balance, and open-order reconciliation; fill/settlement promotion still requires a dedicated acceptance gate |
| Tick/LOB and multi-venue streaming connectors | `runtime-only` | Connector availability is not a governed research-dataset claim |
| CEX Campaign factor/model search | `governed-research` | Continuous GP and native Ridge/CART/Burn MLP; per-round selection and replay stop pre-holdout, with immutable results and charged trial limits |
| Legacy Formula search with GP, MCTS, and Bayesian optimization | `diagnostic / legacy` | Retained evaluator and Formula promotion contracts do not replace the CEX Campaign entrypoint |
| Offline Q-learning | `lab-only` | Search-policy experiment; blocked from holdout, promotion, allocation, and runtime authority |
| OpenAI-compatible hypothesis/failure critic | `lab-only` | Optional `ALPHA_LLM_*` calls; outputs remain evidence/proposals |
| Prediction-market probability-blend LoopRun | `governed-research` | BTC/SOL five-minute event lane only; Rust schema, budget, event-disjoint evaluator, and content-addressed ledger; no order authority |
| Purged walk-forward and sealed evaluation | `governed` | Legacy Formula and separate supervised closed-family contracts; search results alone cannot open holdout or authorize runtime |
| Native Rust contract-model training | `governed-lab` | Burn 0.20.1, point-in-time rows, immutable dataset binding, deterministic seed, Burnpack (`FrozenModel`) artifact; never self-promotes |
| ONNX runtime loading | `retired` | `DeploymentIntake` fail-closed rejects ONNX bundles; historical ONNX bundle tags remain read-only ledger metadata |
| Signed Formula Paper/Shadow handoff | `implemented` | Ed25519 verification, runtime-owned approval evidence, policy binding, durable nonce and audit records |
| Runtime attribution and follow-up learning | `implemented` | Signed deployment/strategy-scoped events; validator-gated lab policy adoption |
| Live-small runtime activation | `disabled` | Human eligibility evidence does not bypass the runtime fail-closed gate |
| Repository language boundary | `rust-and-python` | Research, training, evaluation, and runtime code can use Rust or Python ([ADR-0006](docs/architecture/ADR-0006-python-allowed.md)); no model path has a silent, synthetic, or mock fallback |
| Prediction-market live tape recorder | `canonical-collector` | `hft-collector` (`polymarket-market-recorder`) records live Polymarket market tapes with broadcast-lag gap markers; the transitional `rust_hft/prediction-markets` workspace is retired |
| Real alpha profitability | `not claimed` | Requires real point-in-time data, valid evaluation, and venue soak evidence |

## Architecture

The CEX research path crosses these separate evidence and authority boundaries:

```mermaid
flowchart LR
    D["Governed immutable inputs"] --> C["CEX Campaign freeze / finalize / dispatch"]
    C --> S["Bounded rounds: search / validation / replay"]
    S --> E["Pre-holdout result / settlement / independent readback"]
    E -->|"negative + admitted follow-up"| L["Typed learning plan within root budget"]
    L --> C
    E -->|"closed family + separate final grant"| F["Independent selection / replay / one sealed holdout"]
    F -->|"qualifying evidence"| P["Governance: promotion / signed bundle"]
    P -->|"separate activation contract"| R["Rust runtime verifier"]
    R --> X["Paper / Shadow; LiveSmall disabled"]
```

The research plane exposes no order or trade command and has no execution-adapter dependency. Runtime hard limits always clamp proposed limits; unknown account or reconciliation state halts live execution.

## Binance Prediction quotes

Use the [Binance Wallet Prediction market-data API](https://developers.binance.com/en/docs/catalog/web3-wallet-prediction-trading/api/rest-api/market-data)
to discover markets and read outcome books. Supply `BINANCE_PREDICTION_API_KEY`
and `BINANCE_PREDICTION_API_SECRET` through your secret manager. The reader
uses signed GETs only. It never uses ordinary spot or futures variables.
Check [account eligibility and API access](https://www.binance.com/en/support/faq/detail/5d6f65bc34ff40799b17d84e3630d1f0)
separately. Error `-2015` can indicate a key, IP restriction or permission issue.

Run from the repository root. Select a `marketTopicId` from `list`, then a
`marketId` from `detail`. Replace the example IDs with the returned IDs.

```bash
cargo build --manifest-path rust_hft/Cargo.toml --locked -p hft-data-adapter-binance-prediction --bin binance-prediction-quotes
reader=rust_hft/target/debug/binance-prediction-quotes
"$reader" list 0
"$reader" detail 4229564
"$reader" books 4229564 5567895
```

`list` reads one page of up to 20 topics at the given offset. `detail` shows
each market's `tradingStatus` and full token IDs. `books` rechecks the topic
and queries each selected Predict.fun outcome separately (maximum 16).
The JSON contains bid and ask levels with exchange timestamps in microseconds.
These sequential snapshots are not simultaneous. Missing sides or mismatched
tokens fail the command. Copy `symbol_catalog` and `data_config.outcomes` into
the [quotes-only example](rust_hft/config/dev/binance_prediction_quotes_only.yaml.example).
Keep token IDs as strings. The command does not start a collector or enable trading.

## Focused Validation

Run the affected checks from the repository root. Each example names the
package's owning workspace; the list is not a required suite for every change.

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-collector
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-governance-contracts -p hft-foundry-seam
cargo clippy --manifest-path rust_hft/Cargo.toml --locked -p hft-collector --all-targets --features collector-binance --no-deps -- -D warnings
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-live --no-default-features --features formula-strategy,binance --test deployment_envelope
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-execution-adapter-binance-prediction
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-runtime --features binance-prediction
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-live --no-default-features --features formula-strategy,bitget --test deployment_artifacts
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-infra-secrets --test tracked_secrets_contract -- --nocapture
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-live --no-default-features --test deployment_artifacts
```

Audit the unified lockfile from `rust_hft`:

```bash
(cd rust_hft && cargo audit --no-fetch)
```

Use `rust_hft/scripts/cargo-scoped.sh` for explicit package sets. For workspace
ownership or dependency-boundary changes, run
`bash .github/scripts/test-rust-workspaces.sh` and
`bash .github/scripts/check-structural-ratchets.sh`.
Release graphs, container builds, and Kubernetes validation follow the selected
CI jobs and the applicable production gate.

## Entry Points

- [Task and symptom navigation](docs/agents/scenarios.md)
- [Canonical architecture](rust_hft/ARCHITECTURE.md)
- [Monday V2 system-boundary ADR](docs/architecture/ADR-0001-monday-v2-system-boundaries.md)
- [Production deployment](rust_hft/deployment/PRODUCTION_DEPLOYMENT.md)
- [Repository layout](docs/architecture/REPOSITORY_LAYOUT.md)
- [Prediction-market integration](docs/architecture/PREDICTION_MARKETS.md)
- [Research and model boundary](docs/architecture/RESEARCH_MODEL_BOUNDARY.md)

DuckDB is the local research control-plane source of truth. Raw and large derived market data belongs in content-addressed trace/Parquet artifacts; ClickHouse is optional analytics storage, not control-plane authority.

## Optional local Blaze experiment

See [Blaze local development](docs/blaze-local-development.md) for scoped commands and comparison steps.
