# Monday Rust Architecture

## Trust Domains

```mermaid
flowchart TB
    subgraph Research["Cold research and control plane"]
        LR["CEX Campaign / prediction LoopRun contracts"]
        DM["Governed Data Missions"]
        AE["Search, evaluation, failure learning"]
        AS["DuckDB lineage and policy memory"]
        LR --> DM --> AE --> AS
        AS --> AE
    end

    subgraph Governance["Promotion and deployment authority"]
        PR["Immutable promotion"]
        SB["Content-addressed strategy bundle"]
        DE["Signed DeploymentEnvelope"]
        PR --> SB --> DE
    end

    subgraph Runtime["Deterministic Rust runtime"]
        RV["hft-live verifier"]
        MD["Market data"]
        ST["Strategy"]
        RK["Risk / OMS / reconciliation"]
        EX["Execution adapters"]
        RV --> MD --> ST --> RK --> EX
    end

    AS --> PR
    DE --> RV
    Runtime -->|"append-only scoped attribution"| AS
```

| Domain | Owns | Must not own |
| --- | --- | --- |
| Research | Goals, datasets, hypotheses, candidates, evaluation, failure evidence, learning directives | Credentials, orders, runtime resume, hard risk increases |
| Governance | Promotion records, approvals, bundle/envelope binding and signing | Market connectivity or direct execution |
| Runtime | Trusted keys, policy caps, nonce/audit state, account truth, risk, OMS, cancel, reconciliation, execution | LLM-driven decisions or unverified artifacts |

## Research foundation migration boundary

`research-core/platform` adds typed DataViews, PG task/result authority, fixed
Job lifecycle and distinct Build/Run/Session contracts. It starts paused, has no
DuckDB fallback, and does not activate a provider. The DuckDB research path above
remains legacy production code until a separately verified quiescence/migration
Gate; there is no dual-active authority. Native grants, scientific worker inputs
and Session transport still require integration before cutover. See
[the implementation and acceptance boundaries](../docs/architecture/RESEARCH_FOUNDATION.md).

## Durable Packages

- `alpha-harness/domain`: Campaign/family, mission, LoopRun, candidate, evaluation, learning and scientific bundle contracts.
- `governance-contracts`: signed deployment, fixed executable runtime bundle and signed runtime attribution contracts.
- `alpha-harness/store`: DuckDB migrations and append-only control-plane repositories.
- `research-core/search-kernel`: domain-neutral deterministic UCT selection,
  topology and reward statistics. It owns no candidate grammar, evaluator,
  dataset, or storage contract.
- `alpha-harness/engine`: research-domain search adapters, GP/MCTS/Bayesian
  engines, causal evaluator, bounded LLM client, offline-RL lab engine, and
  learning coordinator. Domain checkpoints bind candidates and evaluator state
  around the shared UCT mechanics.
- `alpha-harness/app`: structured CLI for data, loops, missions, evaluation, promotion, approvals, policies, feedback, and signing.
- `tools/collector`: streaming connectors plus governed public Binance OHLCV acquisition.
- `market-core` and `data-pipelines`: events, runtime construction, venue market data, and replay.
  The live quote/depth/recovery contract is defined in
  [`docs/architecture/MARKET_DATA_HOT_PATH.md`](docs/architecture/MARKET_DATA_HOT_PATH.md).
- `strategy-framework`: deterministic Formula, FrozenModel (Burnpack/Ridge/CART), and ProbabilityReversal strategies.
- `risk-control`: risk checks, OMS, portfolio accounting, reconciliation policy, and sentinel controls.
- `execution-gateway`: venue-specific execution adapters.
- `apps/live`: signed envelope intake, runtime startup, nonce ledger, audit, and attribution output.

The research crates do not depend on execution adapters and expose no order, cancel, wallet, or transaction command.

### Frozen supervised inference

`research-core/manifest` owns the fitted Ridge, CART and portable Burn MLP
representations and their deterministic prediction and decision-policy arithmetic.
The research engine uses these same implementations; historical Burn diagnostics
without parameters remain readable audit records and cannot execute.
`research-core/factor-dsl::model_program` binds exact ordered factor ASTs,
orientation, fitted weights, observation clock, instrument and costs. Unsupported
runtime features and invalid parameters fail validation instead of producing
substitute inputs.

The `FrozenModel` runtime configuration uses the existing Formula strategy actor,
clock, causal history, position sizing, intent and risk paths. Its model magnitude
sets a fraction of the configured maximum notional; disconnects reset history and
hysteresis. The execution contract must match the frozen instrument, venue,
cadence and spread policy. This factory capability alone is not a promotion or
deployment authorization: canonical candidate freezing, independent selection,
sealed holdout and signed bundle intake must separately establish that authority.

## Multi-Venue And Market-Family Modules

Monday is one trading system. Venue variation lives behind the market-data and
execution interfaces, with one Adapter per exchange. The existing Binance,
Bybit, Bitget, Polymarket, and Binance Prediction Adapters share the same runtime-owned
risk, OMS, reconciliation, cancellation, and execution authority.

Prediction markets are a market-family module at `prediction-markets`, not a
parallel product or execution stack. That module owns event-settlement datasets,
probability evaluation, replay, research, and operator views. Polymarket-specific
connectivity stays in the canonical data and execution Adapter directories.
Imported paper/runtime contracts inside the module are transitional migration
debt, not production authority; they may only shrink until canonical Monday
interfaces replace them.
Continuous-contract and event-settlement research keep different evaluator
implementations because their labels and evidence differ, while sharing Monday's
governance and runtime interfaces.

The nested Rust 1.98.1 workspace under `prediction-markets` is a transitional build
seam for the imported PLOY code. Existing `ploy-*` names remain compatibility
identifiers only; new core capabilities must be placed in the canonical Monday
module that owns them. See `../docs/architecture/PREDICTION_MARKETS.md` and
`../docs/architecture/REPOSITORY_LAYOUT.md`.

## CEX Campaign Execution

The production CEX entrypoint is `mission campaign-freeze` →
`mission campaign-finalize` → `mission dispatch submit` → generated
`mission campaign-execute`. Immutable input/source/image identities and signed
trial/resource limits bind the admitted work. Round results, Campaign winner or
negative outcome, terminal settlement, and independent readback provide the
completion evidence. The [reusable coordinator](../docs/research/CAMPAIGN_WORKFLOW.md)
uses the same seam and resumes recorded stages without resetting a budget or
Job identity.

Each supervised search Campaign stops pre-holdout. The separate
[closed-family final evaluation](../deployment/aliyun/research/README.md#final-evaluation-of-a-closed-family)
requires family closure and its own grant. It freezes fitted winners, evaluates
independent selection and replay, and consumes at most one global holdout claim.
Its native implementation checks do not prove a cloud run or runtime cutover;
promotion and runtime intake require their own evidence.

## Legacy LoopRun Contract

The retained continuous-contract `LoopRun` implementation advances only through
persisted evidence:

1. `Researching`
2. `WalkForwardKept`
3. `HoldoutPassed`
4. `PaperHealthy`
5. `ShadowHealthy`
6. `LiveSmallEligible`

The declared target stage, not candidate count, determines success. Awaiting evidence pauses the run; budget exhaustion, mission failure, and policy completion are distinct terminal reasons. Exact MCTS/Bayesian state, observations, iterations, and hashes are checkpointed so resume does not restart a different search.

Repeated failures may create one idempotent follow-up mission. A learning directive can alter only a future lab search policy after deterministic validation. It cannot alter a runtime hard cap or authorize capital.

These legacy stages are diagnostic implementation surfaces, not alternate CEX
production entrypoints. Prediction-market `prediction execute` retains its
separate bounded probability-blend LoopRun and event-disjoint evaluator; it has
no order authority. Scheduling either lane is not completion evidence.

## Data And Time

Governed research rows preserve exchange event time, receive time, availability time, and ingestion time. Historical candle availability is strictly after candle close. Dataset artifacts are content-addressed and their exact manifest must match an immutable DuckDB registry revision before mission execution or sealed evaluation.

The Binance OHLCV v2 acquisition path rejects open/partial candles, duplicates, gaps, stale windows, non-finite values, invalid OHLC relationships, non-positive prices, negative volume, time-bound violations, identity mismatch, row-count mismatch, and artifact hash mismatch. A failed real acquisition writes failure evidence and never falls back to synthetic data.

Streaming connector availability is a runtime capability, not proof that the same source is supported by the governed research loader.

## Evaluation And Promotion

- Formula signals use causal operators and an explicit zero position for zero signal. Proposal engines receive label-free metadata rather than evaluation rows.
- Purged walk-forward and sealed-holdout v3 evidence evaluates raw factor values before position mapping with time-series IC, RankIC, ICIR, RankICIR, and positive-IC ratio.
- Trading evidence then persists per-fold and aggregate rows, trades, post-cost return, drawdown, per-observation net Sharpe, raw score, adjusted score, config, and failure reasons.
- Mission policy pre-registers the multiple-testing family; the evaluator applies a Gaussian expected-maximum haircut without claiming full DSR or PBO.
- Domain and store layers recompute evidence, evaluator config/metrics hashes, candidate binding, and bundle hash before promotion.
- Legacy Formula promotion requires a canonical Formula v3 candidate with predictive and trading gates. Native supervised promotion evidence belongs to the separately granted closed-family final-evaluation path above; pre-holdout scores do not supply it.
- Offline RL remains lab-only and is blocked from holdout and promotion.
- ONNX runtime execution is retired; `hft-live` fail-closed rejects ONNX bundles while retaining read-only serde schema tags for historical ledger decoding.

No passing result, candidate count, or profitability claim is fabricated. DuckDB replay proves plumbing and lineage, not alpha.

## Deployment Safety

The producer validates full scientific evidence and emits
`monday.runtime_bundle.v1`. Runtime consumes fixed inference and execution state,
with the original scientific bundle identity, rather than evaluator structures.
The signed envelope and exact approval scope bind the projected runtime hash.
Scientific promotion history retains its original hash. This schema transition
requires a fresh matching handoff and approval; it does not resume a runtime or
grant live-small authority.

The runtime verifies current config/risk hashes, account, venue, instruments, intent types, limits, validity window, envelope signature, runtime-owned approval evidence, and durable nonce before preparing activation. The order is pre-activation audit fsync, nonce reservation/fsync, runtime construction, then signed activation attribution.

Paper forces paper execution. Shadow also uses simulated Paper execution, but emits Shadow-scoped attribution so fills and portfolio health are measurable without sending a real venue order. `LiveSmall` remains disabled even when eligibility evidence exists; a human approval cannot bypass missing real-venue acceptance tests.

Runtime accounting uses exact decimals and covers long/short increases, partial closes, full closes, and position crossing. Unknown balance, position, open-order, sequence, or reconciliation state halts live execution. Emergency mode rejects new intents and cancels locally open orders; universal reduce-only flattening is not claimed.

## Storage

- DuckDB: goals, missions, lineage, registries, evaluations, approvals, feedback, policy revisions, and memory.
- Trace/Parquet: raw and large derived research datasets.
- ClickHouse: optional streaming analytics, not control-plane truth.
- Runtime-owned files: deployment trusted keys, approval policy, feedback signing key, nonce ledger, audit log, and signed attribution feedback.

## Build Discipline

Use the six owning manifests in `workspaces.json` for package-scoped checks.
The root package belongs to `runtime/Cargo.toml`; Alpha packages belong to
`research-core/Cargo.toml`, and collector belongs to `data-pipelines/Cargo.toml`.

Default members differ by owner. Research defaults to `hft-search-kernel`;
runtime and Prediction have separate application selections. A default Cargo
command does not validate every package or workspace.

Use `scripts/cargo-scoped.sh` for explicit package sets across owners. Select an
owning manifest for feature matrices and named tests. From the repository root,
run `bash .github/scripts/test-rust-workspaces.sh` after ownership or dependency
boundary changes. It checks registered owners and normal dependency closures,
including Prediction's default, db, and full feature selections.

Reuse existing build caches. Release feature graphs, production image builds,
and Kubernetes validation follow the selected CI jobs and applicable release
or production gates. A parameter-only research Run reuses its verified Build.
