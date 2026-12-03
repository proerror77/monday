# Monday Repository Layout

## Rule

Monday is one multi-venue trading system. Directories follow the module that owns
an interface, not the source repository, exchange brand, deployment host, or
temporary project name that first introduced the implementation.

## Canonical roots

| Path | Owns | Must not own |
| --- | --- | --- |
| `rust_hft/market-core` | Shared market, instrument, order, fill, and runtime interfaces | Venue authentication or wire formats |
| `rust_hft/data-pipelines` | Acquisition, normalization, replay, and venue market-data Adapters | Orders or account mutation |
| `rust_hft/prediction-markets` | Event-settlement research, probability evaluation, replay, and operator tooling | A second risk, OMS, reconciliation, or execution stack |
| `rust_hft/strategy-framework` | Deterministic strategies and typed intent production | Direct venue calls |
| `rust_hft/risk-control` | Risk, OMS, portfolio truth, and reconciliation policy | LLM or research decisions |
| `rust_hft/execution-gateway` | Venue execution interfaces and concrete Adapters | Research evaluation |
| `rust_hft/apps` | Runtime composition and operator entrypoints | Duplicated domain implementations |
| `rust_hft/deployment` | Venue-neutral runtime images, manifests, and release packaging | Provider-specific host inventory or cloud credentials |
| `deployment/aliyun` | ECS, ACK, OSS, systemd, release, and health-control assets | Trading decisions or research models |
| `docs/architecture` | Current architecture and ownership contracts | Generated reports or abandoned plans |
| `docs/reports` | Dated evaluation and operational evidence | Canonical interfaces |

`products/ploy` is retired. PLOY remains only as a compatibility name for
imported crates, binaries, and provenance records while capabilities migrate to
their canonical Monday modules.

## Placement decision

Before creating a directory, answer these questions in order:

1. Does it implement an existing market-data or execution interface for one
   exchange? Put it beside the other Adapters at that seam.
2. Is it reusable market, order, risk, or strategy behavior? Put it in the
   canonical core module that owns that interface.
3. Is it specific to event settlement, probability calibration, or prediction
   research? Put it in `rust_hft/prediction-markets`.
4. Is it a cloud/runtime asset? Put it under `deployment/aliyun` or the owning
   runtime's `deployment` directory.
5. Is it generated, cached, downloaded, or local agent state? Ignore it; do not
   create a new tracked root.

Do not create root-level `common`, `shared`, `utils`, `misc`, `new`, or
exchange-branded product trees. A new root requires an architecture change that
names its interface, callers, invariants, failure modes, and owner.

## Cargo build boundaries

`rust_hft/workspaces.json` registers six functional Cargo workspaces. Each owns a
lockfile and resolves features independently with Rust 1.98.1 and resolver 2.
Source paths remain stable. Each package declares exactly one workspace owner.

| Workspace manifest below `rust_hft` | Responsibility |
| --- | --- |
| `shared/Cargo.toml` | Shared market, governance, configuration, research contracts, and the frozen V3 Ontology schema (`hft-ontology-schema`, [ADR-0005](ADR-0005-foundry-ontology.md)) |
| `data-pipelines/Cargo.toml` | Protocols, adapters, acquisition tools, and the independent market conversion/import pipeline |
| `research-core/Cargo.toml` | Scientific search, training, backtest, and Alpha harness |
| `research-core/platform/Cargo.toml` | Thin PG/CH research control, compute lifecycle, and the frozen V3 Ontology projection/actions/gateway ([ADR-0005](ADR-0005-foundry-ontology.md)) |
| `runtime/Cargo.toml` | Live composition, strategy runtime, risk, OMS, execution, gRPC operator control, and the frozen off-hot-path Runtime Twin export ([ADR-0005](ADR-0005-foundry-ontology.md)) |
| `prediction-markets/Cargo.toml` | Existing event-settlement research and operator tooling |

Use the owning manifest for feature matrices. `scripts/cargo-scoped.sh` routes
explicit package lists to their owners. No default command builds all workspaces.
Cross-domain path dependencies and their contract tests remain explicit.

### Researcher version and evaluation boundaries

`research-core/agent-contracts` declares the shared Cargo owner. It owns immutable
researcher configuration, bounded ranking proposals, frozen meta-study task and
resource identities, and signed evaluation/cost receipt wire formats. These are
data contracts and pure validation, with no database, transport or scientific
implementation. Receipt JSON carries no authority by itself.

The control platform's `researcher-verification` feature checks independently
configured evaluator and cost keys, actual receipt bytes, the frozen comparison,
and a parent/revision condition before changing an in-memory incumbent. Only
experience ranking may differ in this first implementation. It does not activate
PG, create a second experiment ledger, authorize a meta run, or prove an executed
evaluation. Persistent adoption, worker execution and subsequent version
consumption require their own control/research integration and real evidence.
The pure verifier accepts only a first Attempt for each frozen Run. Retried or
uncertain attempts need complete cumulative cost and exposure ledger evidence
before they can be admitted by a later storage adapter.

`research-core/agent-improvement` belongs to the research owner. Its fixed library
entry consumes canonical configuration bytes, verifies the complete frozen
development corpus and query, and applies the selected experience ranking. It
emits the actual selected context and a configuration-consumption receipt. That
receipt has no adoption, grant or scientific-result authority. Control imports
this leaf only in tests; its normal dependency graph excludes the consumer.

Control can prepare those bytes from a verified decision and an actually applied
in-memory head, then check their full hash against the next Run's configuration
and query view. This metadata preflight neither reserves nor submits a Run.
The existing CEX worker configuration whitelist stays closed to this format.
Active-head storage, qualified corpus export, worker staging and real execution
still need their own authority adapters and receipts.

Research algorithms remain in the research owner. Control invokes published
programs through existing Build/Run/Task/Attempt boundaries; it does not import
`alpha-domain`, `alpha-engine`, fitters or evaluators to make an adoption decision.

### Market data and execution selection

Venue ownership does not combine quote transport with account mutation.
`hft-live` exposes separate `*-data` and `*-execution` features for its Binance,
Binance Prediction, Bitget, Bybit, and Polymarket adapters.
The existing venue feature selects both. Build with `--no-default-features`
when selecting a single function; defaults include Bitget execution.

| Function | Interface | Required behavior |
| --- | --- | --- |
| Quotes and depth | `hft-ports::MarketStream` | Data-only builds exclude concrete execution adapters; `quotes_only` prevents execution workers |
| Venue orders and account reports | `hft-ports::ExecutionClient` | Execution-only registration does not require the same venue's data adapter; canonical fresh quote and account checks still apply |
| Risk, OMS and reconciliation | `risk-control` and the canonical engine | Every accepted intent uses the existing shared order envelope and account authority |

An execution feature only includes an implementation. Signed admission,
runtime-owned policy and Paper/Shadow/Live gates determine its authority.
The explicitly configured in-process simulator remains available to replay;
it does not create another venue execution path.

The shared owner includes `hft-cex-research-input`: immutable CEX DataView contracts,
bounded binary decoding, and verified batch reuse. Backtest and control consume
this crate directly. SQL plans and HTTPS acquisition remain in the control
implementation; the input crate has no database or provider dependency.
Frozen feature-matrix and OHLCV trace contracts, their point-in-time validation,
and content-addressed feature import also belong to this input crate. Collector
and scientific workers use that single implementation. Network acquisition and
inventory discovery remain in collector and the operator feature.
Prediction event/settlement inputs remain in their prediction owner. A shared
Cargo owner does not make CEX time-horizon labels valid for event settlement.

The explicit `feature-jsonl` input feature owns the existing PIT JSONL types,
validation and IO. Materializers and CEX consumers use this single implementation.
It preserves historical v2 reads, v3 writes, byte identity and PIT clocks.
The feature does not include acquisition, providers or database dependencies.
The CEX worker retains the shared app, store, data protocols and worker
verification/IO crates. Its normal graph excludes collector telemetry,
acquisition adapters, the control application and cluster dispatch.

`hft-prepared-market-io` is the shared owner of bounded numerical Parquet IO.
Its feature/target shard writers and `FeatureParquetReader`/`TargetParquetReader`
serve the data-service producer and CEX streaming consumers. The original codec
has one implementation; `hft-research-manifest` retains pure request, receipt,
coverage, hash and format-limit contracts. Pure manifest, governance and runtime
consumers do not import Parquet. The `market-parquet` feature explicitly includes
this IO dependency. Streaming-only GP consumers exclude Parquet and this IO
dependency.

The build boundary does not grant product or execution authority. Existing
`ploy-*` names remain compatibility identifiers. New packages use functional
Monday names. Legacy prediction risk and execution contracts remain migration
debt; they cannot gain another concrete venue adapter.

## Research product boundaries

`hft-research-artifacts` is a shared crate for bounded input transport, safe
filesystem outputs, and immutable result publication. It has no acquisition,
model, market-specific task, database, or execution dependency.

`hft-prediction-research-worker` belongs to the Prediction workspace. It owns
snapshot transport and execution through the existing event-settlement research
binaries. It cannot import the CEX harness, training engine, backtest, collector,
or control platform. CEX uses the same artifact interface without importing
Prediction's worker.

The product catalog publishes CEX `research-runner`, Prediction
`prediction-research-runner`, and CEX `campaign-cycle-controller` independently.
Each image contains only its catalog programs. The operator's Prediction dispatch
command belongs to `hft-prediction-research-operator`. Its independently built
`monday-prediction-operator` renders, submits and reads back Jobs that launch
`monday-prediction-worker` in the Prediction image. Operator hosts supply the
existing cluster client and explicit context; scientific Jobs do not receive
cluster credentials.

`hft-research-dispatch-io` owns shared cluster operations. Pure immutable object
URL identity belongs to `hft-research-artifacts`, so workers can validate object
bindings without importing cluster operations. Dispatch imports no venue,
scientific model, scheduler, database, risk or execution crate. CEX Campaign and
holdout object bindings remain CEX-owned.
The CEX harness contains no Prediction command or Prediction-owned dependency.

`hft-research-worker-contracts` owns the shared task, lease, Run, native admission
and result wire identities, including their strict receiver validation. It has
no transport, database or scheduler dependency. `hft-research-worker-io` owns
bounded archive verification, private configuration staging and the existing
Attempt-scoped HTTPS artifact writer. It consumes those contracts directly.
The control platform owns signature issuance, PG import, Task state transitions,
checkpoint staging and provider clients. Both consumers use the single contract
implementation; the platform does not export compatibility aliases.

`alpha-engine` selects the persistent search kernel and LLM proposals separately.
The `kernel` feature includes the original budgeted search implementation. The
`llm` feature includes the original HTTP proposal and failure-critic client.
The diagnostic CEX harness explicitly enables both; deterministic search callers
can select `kernel` without including the LLM client in their normal dependency
graph. Build tools retain their own transport dependencies.

The harness's default `operator` feature includes that LLM client and the
operator CLI, legacy loop controller, prepared-input verification and approval commands.
`hft-cex-research-worker` disables defaults and selects only `scientific`.
It retains `kernel` and `fitting`, frozen input checks, native Campaign execution,
independent final evaluation and result readback. Governance handoff helpers
remain available to scientific tests, without entering the worker's normal graph.
The worker still consumes shared application and scientific store code.
Its normal graph excludes collector, ClickHouse, venue acquisition adapters and
the control platform application. Native signature, lease, budget and result
bindings are verified through the shared worker contracts and IO.
Cluster submission, controller and operator entrypoints compile only for the
operator or its tests. The worker retains pure Job rendering and execution
binding verification, while its normal graph excludes cluster IO.
Representation identities still bind their input algorithms and materializer
sources. Removing unrelated application dependencies does not remove that
scientific provenance or prevent those inputs from invalidating a build.
`hft-cex-data-preparation` belongs to the data workspace and builds
`monday-cex-prepare`. It owns archive selection, frozen inventory creation,
materializer process limits, and immutable preparation output. Its normal graph
excludes the research engine, dispatch and control platform. The operator normal
graph excludes collector, ClickHouse and venue acquisition adapters.

Shared `cex-input` inventory and preparation modules verify the original request,
selection, inventory, receipt and output bytes. They do not acquire data or launch
processes. Materialization codecs and market source verification also live there.
`research-manifest` owns the canonical Binance market and ordered source digest.
The producer and controller use these single implementations.

Controller `start` and Study handoff consume independently completed preparation.
Missing or invalid evidence produces `needs_preparation` before child dispatch.
The controller image excludes materializers and their entrypoint. Existing data
Jobs temporarily use `research-runner`, which includes a separately compiled
preparation program. An independent data OCI product and actual deployment
migration remain held. The shared legacy image still couples product rebuilds.

The published operator and worker use separate build recipes. A combined Cargo
package selection unifies their features and does not verify this boundary.

## Runtime strategy handoff

`rust_hft/governance-contracts` owns the fixed `monday.runtime_bundle.v1`
artifact and signed runtime attribution schema. `alpha-domain` validates complete
scientific evidence and projects only executable Formula, CEX execution, frozen
parameters or ONNX metadata. `hft-live` consumes that projection; its normal and
full graphs reject research domain, evaluation, store and training. Scientific
fixtures are explicit dev-only consumers. ONNX metadata has one shared owner.

The scientific promotion remains immutable audit evidence. Its hash is
`source_bundle_hash`; the runtime projection has its own `bundle_hash`. The signed
envelope and exact operator approval must bind the runtime hash. Old scientific
handoff files cannot activate the new intake. Historical DB records remain
readable; there is no compatibility fallback.

## Enforced invariants

- `products/ploy` must not exist.
- Monday owns both Polymarket market-data and execution Adapters.
- Prediction research has no direct order, wallet, cancel, or reconciliation path.
- Only `rust_hft/risk-control` and `rust_hft/execution-gateway` own live account mutation.
- Legacy prediction-market deployment and infrastructure trees remain historical
  until a separately reviewed migration moves an asset into active Monday operations.
