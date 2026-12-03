# ADR-0004: Monday V3 Full-Stack Palantir Ontology Architecture

- **Status:** Superseded on 2026-12-03 by [ADR-0005](ADR-0005-foundry-ontology.md). MDN Foundry is the only Ontology engine. The V3 code is frozen and retires in steps. The text below is a historical record, not a current instruction.
- **Earlier status:** Accepted for Phase 1+2 parallel `control`-workspace bootstrap (based on post-Wave-2 `main` `93cb457e8`). Does not authorize production DB activation, cloud deployment, Gate execution, or `LiveSmall` activation.
- **Date:** 2026-12-02
- **Scope:** Full-stack architectural evolution from Monday V2 ([ADR-0001](ADR-0001-monday-v2-system-boundaries.md)) to a Palantir-style Ontology-driven control, semantic, and decision architecture spanning Data, Research, Governance, Runtime Control Views, and Operations. Reflects Wave 2 (#1451) retirement of ONNX, Ondo Perps, dead crates, retired adapters, and Gen-1 collector; defers `alpha-harness`, `prediction-markets`, and `runtime` wiring until Wave 3 merges.
- **Supersedes / Amends:** Amends [ADR-0001](ADR-0001-monday-v2-system-boundaries.md) on cross-plane modeling and control seams; preserves [ADR-0002](ADR-0002-rust-lob-release-identities.md), [ADR-0003](ADR-0003-ax-agent-execution.md) (closed without AX adoption), and all cryptographic, holdout, and deterministic execution safety invariants.
- **Companion Plan:** [Monday V3 Ontology Migration Plan](../plans/2026-12-02-monday-v3-ontology-migration.md)

## 1. Context & Problem

Monday V2 establishes strong trust boundaries across five planes (`Data`, `Research`, `Governance`, `Runtime`, `Operations`) and six isolated Cargo workspaces (`shared`, `data`, `research`, `control`, `runtime`, `prediction`). However, this contract-and-evidence architecture currently suffers from four structural frictions as full-stack automation and agent-assisted research scale:

1. **Fragmented entity models across stores**: Core domain concepts live in separate schemas with manual glue—`alpha-harness/domain` and DuckDB control tables, `research-core/platform` PostgreSQL tables (`research.views`, `research.build_artifacts`, `research.runs`, `research.tasks`, `research.results`), `governance-contracts` JSON bundles, and `apps/live` / `risk-control` runtime state. Cross-plane lineage requires bespoke code per query.
2. **Imperative, scattered state mutations**: State transitions are dispersed across CLI subcommands (`alpha-harness/app`, `researchctl`), SQL functions, and service handlers. Preconditions, idempotency, authority checks, and readback rules are re-implemented per entrypoint instead of declared once as typed Action contracts.
3. **Narrow, rigid agent interface**: `research-core/platform/src/agent_api.rs` exposes only three hardcoded RPCs (`research.submit`, `research.status`, `research.artifacts`), while `alpha-domain::representation` models tool capability declarations separately. Agents cannot safely traverse authorized object graphs or query structured operational experience (`Condition -> Action -> Outcome`).
4. **Disconnected runtime observability and control**: Runtime telemetry (`RuntimeAttributionEvent`, `OmsState`, `PortfolioState`, `SentinelState`, `ReconciliationException`) and operational controls (`GateVerdict`, `ReleaseUnit`, `RolloutTransition`) are not projected into a unified digital twin connected to upstream research and governance lineage.

Palantir Foundry's **Ontology** architecture solves this exact class of problem by separating a system into three cohesive layers:
- **Semantic Layer**: Typed Objects, Links, Properties, Time-Series Properties, and Interfaces backed by authoritative storage.
- **Kinetic Layer**: Declarative Action Types (governed writes with preconditions, permissions, and audit trails) and Functions on Objects (deterministic read/compute queries).
- **Dynamic / AI Layer**: Security-trimmed Agent tooling and closed-loop decision workflows operating exclusively through Ontology Objects, Links, Functions, and Actions.

## 2. Core Architectural Decision: Dual-Tier Full-Stack Ontology

Monday adopts a **Full-Stack Palantir Ontology** across all five planes using a **Dual-Tier Enforcement Model** (modeled after industrial/edge Foundry deployments):

```mermaid
flowchart TB
    subgraph Dynamic["Dynamic / AI & Operator Layer"]
        OP["Human Operators / UI / CLI"]
        AG["Research & Ops Coding Agents"]
        API["Ontology Gateway (Marking & CBAC Enforced)"]
        OP --> API
        AG --> API
    end

    subgraph Kinetic["Kinetic Layer (hft-ontology-engine)"]
        FOO["Functions on Objects (Lineage / ACO / Health / Preflight)"]
        ACT["Typed Action Types (Preconditions / Signing / Fence / Readback)"]
        SEC["Mandatory Markings & CBAC Policy Engine"]
        API --> SEC
        SEC --> FOO
        SEC --> ACT
    end

    subgraph Semantic["Semantic Layer (Unified Object Graph)"]
        OSV2[("PostgreSQL Object Store V2\nObjects / Links / Action Audits / Outbox")]
        TSP[("ClickHouse Time-Series Properties\nLOB / Features / PnL / Latency")]
        BLOB[("OSS Content-Addressed Blobs\nParquet / Burnpack / Signed Bundles")]
        FOO --> OSV2
        FOO --> TSP
        ACT --> OSV2
        OSV2 -.RID & SHA256 refs.-> BLOB
        OSV2 -.TSP bindings.-> TSP
    end

    subgraph Edge["Deterministic Rust Edge & Execution (Zero Dynamic Ontology in Hot Path)"]
        COL["Data Plane: Collector & Materializers"]
        WKR["Research Workers: Prepare / Train / Backtest Jobs"]
        LIVE["Deterministic Runtime: hft-live / Risk / OMS / Execution"]
    end

    ACT -->|"Verified Job / Transfer Actions"| WKR
    ACT -->|"Ed25519 Signed DeploymentEnvelope / Pause Directive"| LIVE
    COL -->|"Immutable Receipts & DataView Projections"| OSV2
    WKR -->|"Independent Byte Readback -> Terminal Settlement"| OSV2
    LIVE -->|"Async Signed Attribution & Twin Snapshots (Read-Only)"| OSV2
    LIVE -->|"High-Frequency Metrics"| TSP
```

### Non-Negotiable Principle: Control Twin vs. Sovereign Hot Path

Including Governance and Runtime inside the full-stack Ontology does **not** put dynamic graph traversal or database queries inside the trading loop:

1. **Zero Ontology runtime on the hot path**: `apps/live`, `strategy-framework`, `risk-control`, and `execution-gateway` stay 100% deterministic static Rust. They never query PostgreSQL, evaluate dynamic JSON schemas, or invoke LLMs on market ticks.
2. **Projection in, projection out**:
   - **Control inward**: Governance and Runtime Control Actions compile down to immutable, content-addressed, Ed25519-signed artifacts (`monday.runtime_bundle.v1`, `SignedDeploymentEnvelope`, or explicit operator pause directives). Local `hft-live` intake independently verifies signatures, policy caps, nonces, and `LiveSmall` fail-closed gates before applying any change.
   - **Twin outward**: Runtime asynchronously exports signed `RuntimeAttributionEvent` records and read-only snapshots of `RuntimeInstance`, `TradingAccount`, `PositionState`, `OrderLifecycle`, `RiskPolicy`, and `SentinelAlert` into the Ontology Semantic Layer.
3. **No raw execution actions**: The Ontology intentionally omits `SubmitOrder`, `ModifyHardRiskCap`, `UnlockLiveSmall`, and `ReadSealedHoldoutRows`. Order generation remains exclusively inside the deterministic Rust runtime.

## 3. Reconciliation with ADR-0001

This ADR revises [ADR-0001](ADR-0001-monday-v2-system-boundaries.md) explicitly where full-stack Ontology changes architectural boundaries, and preserves hard invariants where safety demands it:

| ADR-0001 Rule | ADR-0004 (V3 Ontology) Resolution | Enforcement Mechanism |
| --- | --- | --- |
| Five planes with one-way seams | **Amended**: Unified semantic object graph spans all five planes for read/lineage; writes remain strictly one-way through governed Action Types | `ActionType` admission rules + PG role separation + read-only Runtime Twin exporter |
| Three trust domains (`Research`, `Governance`, `Runtime`) | **Preserved & formalized**: Modeled as Mandatory Security Markings + Principal CBAC in the Ontology, backed by physical Cargo workspace boundaries | Every Object, Link, and Action carries Mandatory Markings; fail-closed query pruning |
| Zero dependency from `hft-live` to research/DB crates | **Preserved**: `hft-live` may depend only on the pure static `hft-ontology-schema` crate (RIDs, metadata, marking tags), never on `hft-ontology-engine` or PostgreSQL | `.github/scripts/test-rust-workspaces.sh` dependency-closure gate |
| Separate CEX and Prediction evaluators | **Preserved via Interfaces**: Shared Ontology `Interfaces` (`ResearchLane`, `DatasetView`, `StrategyArtifact`) enable unified search and operations while concrete `ObjectType` and evaluator contracts stay separate | Distinct concrete Object Types (`CexDataView` vs. `PredictionCohort`) |
| Incremental migration, no big-bang rewrite | **Preserved**: Strangler-Fig migration (Schema -> Read Projection -> Research/Gov Actions -> Runtime Twin -> Agent Surface -> Legacy Retirement) | Each phase has independent tests, rollback path, and stop rules |

## 4. Semantic Layer Specification

### 4.1 Canonical Resource Identifier (RID)

Every Ontology object uses a deterministic, content-addressed or namespace-scoped RID:

```text
ri.monday.<plane>.<object_type>.<identity>
```

Examples:
- `ri.monday.data.data_view.<view_sha256>`
- `ri.monday.research.build_artifact.<artifact_sha256>`
- `ri.monday.research.run.<run_sha256>`
- `ri.monday.governance.runtime_bundle.<bundle_hash>`
- `ri.monday.governance.deployment_envelope.<deployment_id>`
- `ri.monday.runtime.instance.<venue>:<account_id>:<instance_id>`

Content-addressed objects bind `<identity>` directly to their canonical SHA-256 digest. Mutable operational/twin objects use a stable logical identity plus a monotonic `revision` and `observed_at` timestamp.

### 4.2 Shared Interfaces

| Interface | Required Properties | Implementing Object Types |
| --- | --- | --- |
| `ContentAddressedArtifact` | `rid`, `content_sha256`, `schema_version`, `created_at`, `markings` | `RawSegment`, `VerificationReceipt`, `DataView`, `PredictionCohort`, `BuildArtifact`, `Candidate`, `EvaluationRecord`, `StrategyBundle`, `RuntimeBundle`, `DeploymentEnvelope` |
| `ResearchLane` | `rid`, `market_family` (`cex` \| `prediction`), `budget_ceiling`, `status` | `CexCampaign`, `CexStudy`, `PredictionLoopRun` |
| `DatasetView` | `rid`, `market_family`, `split` (`train` \| `validation` \| `holdout`), `pit_clock_policy`, `source_digests` | `CexDataView`, `PredictionCohort` |
| `GovernedTransition` | `rid`, `actor_principal`, `idempotency_key`, `revision_fence`, `audit_receipt_sha256` | `ComputeAttempt`, `PromotionRecord`, `ApprovalGrant`, `RolloutTransition` |
| `TimeSeriesBacked` | `rid`, `clickhouse_series_id`, `metric_schema` | `CexDataView`, `RuntimeInstance`, `TradingAccount`, `PositionState` |

### 4.3 Full-Stack Object Types & Current Source Mapping

| Plane | Object Type | Primary Key / Identity | Current Monday Backing Source | Mutability |
| --- | --- | --- | --- | --- |
| **Data** | `RawSegment` | segment SHA-256 | `hft-cex-data-preparation` / `hft-market-pipeline` raw archives + OSS manifests | Immutable |
| **Data** | `VerificationReceipt` | receipt SHA-256 | `hft-cex-research-input` / verifier receipts | Immutable |
| **Data** | `CexDataView` | `view_id` (SHA-256) | `research.views` + `hft-cex-research-input::DataViewSpec` | Immutable |
| **Data** | `PredictionCohort` | snapshot SHA-256 | `prediction-markets` `ResearchSnapshot` / event cohort | Immutable |
| **Research** | `BuildArtifact` | `artifact_sha256` | `research.build_artifacts` + `research.build_releases` | Immutable |
| **Research** | `Experiment` / `Campaign` | `experiment_sha256` / campaign ID | `research.experiments` + `alpha-harness` campaign ledger | State-tracked |
| **Research** | `ResearchRun` | `run_sha256` | `research.runs` | Immutable spec |
| **Research** | `ComputeTask` | `task_id` (`request_sha256`) | `research.tasks` + `provider_create_operations` | State machine |
| **Research** | `ComputeAttempt` | `(task_id, attempt, fence)` | `research.events` / `research.results` | Append-only |
| **Research** | `AgentSession` / `SessionSnapshot` | `session_sha256` / `snapshot_sha256` | `research.sessions`, `research.session_snapshots` | Append-only chain |
| **Research** | `Candidate` | candidate SHA-256 | `alpha-domain` Formula / FrozenModel / Blend artifacts | Immutable |
| **Research** | `EvaluationRecord` | evaluation SHA-256 | `evaluation_artifacts` + closed-family final eval receipts | Immutable |
| **Research** | `ExperienceRecord` (New: ACO) | experience SHA-256 | New PG table replacing unstructured `research_memory` for structured Condition-Action-Outcome triples | Immutable |
| **Governance** | `PromotionRecord` | `promotion_id` | `promotions` table + scientific promotion receipts | Immutable |
| **Governance** | `StrategyBundle` | `source_bundle_hash` | `strategy_bundles` (`alpha-domain`) | Immutable |
| **Governance** | `RuntimeBundle` | `bundle_hash` | `hft-governance-contracts::RuntimeBundle` (`monday.runtime_bundle.v1`) | Immutable |
| **Governance** | `ApprovalGrant` / `RevocationRecord` | `request_sha256` / approval hash | `research.admissions`, `research.revocations`, `RuntimeApprovalEvidence` | Append-only |
| **Governance** | `DeploymentEnvelope` | `deployment_id` + nonce | `hft-governance-contracts::SignedDeploymentEnvelope` | Immutable signed |
| **Runtime Twin** | `RuntimeInstance` | instance RID | `apps/live` startup/heartbeat + `RuntimePolicyDocument` hash | Twin projection |
| **Runtime Twin** | `TradingAccount` | `venue:account_id` | `portfolio-core::AggregatedAccountView` | Twin projection |
| **Runtime Twin** | `PositionState` | `account:instrument` | `portfolio-core::AggregatedPosition` / `PositionSnapshot` | Twin projection + TSP |
| **Runtime Twin** | `OrderLifecycle` | `client_order_id` | `oms-core::OrderRecord` | Twin projection |
| **Runtime Twin** | `RiskPolicy` / `SentinelAlert` | policy hash / alert ID | `RuntimePolicyDocument`, `SentinelState`, `CircuitBreakerState`, `ReconciliationException` | Twin projection |
| **Runtime Twin** | `AttributionEvent` | event signature/hash | `hft-governance-contracts::SignedRuntimeAttributionEvent` | Append-only signed |
| **Operations** | `ReleaseUnit` | OCI digest + source SHA | `.github/scripts/research-release-products.json` + release receipts | Immutable |
| **Operations** | `GateVerdict` | gate run SHA-256 | Gate readback & evidence artifacts | Immutable |
| **Operations** | `RolloutTransition` | transition ID | Target/rollback identity pair + cutover/readback state | State machine |

### 4.4 Explicit Link Types (First-Class Lineage & Causality Graph)

```mermaid
flowchart LR
    RS["RawSegment"] -->|verified_by| VR["VerificationReceipt"]
    VR -->|materializes| DV["DatasetView"]
    BA["BuildArtifact"] -->|executes_in| RUN["ResearchRun"]
    DV -->|input_to| RUN
    EXP["Campaign / Experiment"] -->|owns| RUN
    RUN -->|dispatched_as| TSK["ComputeTask"]
    TSK -->|produces| CND["Candidate"]
    CND -->|measured_by| EVL["EvaluationRecord"]
    EVL -->|"distills (M:DATA_DEV only)"| ACO["ExperienceRecord"]
    ACO -->|informs| EXP
    CND -->|promoted_by| PRM["PromotionRecord"]
    PRM -->|packages| SB["StrategyBundle"]
    SB -->|projects_to| RB["RuntimeBundle"]
    RB -->|wrapped_in| ENV["DeploymentEnvelope"]
    GRT["ApprovalGrant"] -->|authorizes| ENV
    ENV -->|activates| RT["RuntimeInstance"]
    RT -->|manages| ACC["TradingAccount"]
    ACC -->|holds| POS["PositionState"]
    RT -->|emits| ATT["AttributionEvent"]
    ATT -->|feeds_learning| EXP
    REL["ReleaseUnit"] -->|checked_by| GATE["GateVerdict"]
    GATE -->|permits| ROLL["RolloutTransition"]
    ROLL -->|targets| RT
```

Every Link Type specifies cardinality (`1:1`, `1:N`, `N:M`), direction, immutability, and **Marking propagation rules** (e.g., traversing `Campaign -> EvaluationRecord` never leaks objects whose Mandatory Markings exceed the caller's principal clearances).

## 5. Kinetic Layer Specification (Action Types & Functions)

### 5.1 Uniform Action Execution Contract

Every state-changing operation in Monday V3 executes through an `ActionType` adhering to a 5-stage fail-closed lifecycle:

1. **Validate (`validate`)**: Strict schema check (`deny_unknown_fields`), RID existence and type check, caller Principal CBAC + Mandatory Marking clearance, idempotency key check, and optimistic `revision_fence` verification.
2. **Authorize (`authorize`)**: Verify required cryptographic signatures (Ed25519 approval / build admission / revocation), active budget ceiling, and non-revoked status.
3. **Commit (`apply`)**: Single PostgreSQL transaction writing object mutations, link insertions, an immutable `ontology.action_audits` record, and (when asynchronous external execution is needed) an outbox / `provider_create_operations` intent.
4. **Reconcile (`reconcile`, async actions only)**: External worker/provider dispatch or signed artifact handoff (`K8s/ACS Job`, `hft-live` envelope intake).
5. **Settle (`settle`)**: Independent byte or runtime readback transitions the target object to terminal state. Submission alone never marks an Action settled.

### 5.2 Full-Stack Action Catalog & Authority Matrix

| Plane | Action Type | Allowed Principals | Mandatory Guardrails |
| --- | --- | --- | --- |
| **Data** | `RegisterRawSegment`, `RecordVerificationReceipt` | Collector / Verifier service | Exact SHA-256 + clock/sequence continuity |
| **Data** | `PublishDataView` | Reconciler only (never Agent/CLI) | PG lease/fence + CH row readback + stop confirmation |
| **Research** | `ImportVerifiedBuild` | Release Publisher only | Independent Ed25519 owner approval + OCI/binary GET readback |
| **Research** | `FreezeCampaign`, `SubmitResearchRun` | Operator, Authorized Research Agent | Pre-approved grant/budget, pinned `BuildArtifact`, `M:DATA_DEV` only |
| **Research** | `CancelComputeTask`, `RetireTerminalResources` | Operator, Reconciler | Exact Job/Pod UID readback + empty scope inventory |
| **Research** | `DistillExperienceRecord` | Post-evaluation Verifier only | Source `EvaluationRecord` must carry `M:DATA_DEV` and terminal verdict; never from holdout |
| **Governance** | `CreatePromotion`, `ProjectRuntimeBundle` | Governance Controller | Recomputed hashes + qualifying sealed evidence |
| **Governance** | `IssueApprovalGrant`, `RevokeGrant`, `SignDeploymentEnvelope` | Human / Governance Signer only (never Agent) | Offline/isolated Ed25519 key; revocation locks active admissions |
| **Runtime Control** | `StageDeploymentEnvelope` | Governance/Ops Controller | Delivers signed envelope only; `hft-live` independently verifies signature, nonce, policy caps, `LiveSmall` gate |
| **Runtime Control** | `RequestRuntimePause`, `TriggerEmergencyCancel` | Sentinel, Ops Operator | Fail-safe de-escalation only; writes signed/authenticated control intent |
| **Runtime Control** | `RequestRuntimeResume` | Human Dual-Sign / Ops Authority only | Explicitly denied to all Agents and Research services |
| **Operations** | `RecordGateVerdict`, `ExecuteCutover`, `ExecuteRollback` | Ops Controller | Re-read live target and rollback RIDs immediately before mutation; drift aborts |

**Explicitly Non-Existent Actions (Structural Prohibition)**:
- `SubmitRawOrder`, `CancelSingleVenueOrder`, `ModifyRiskHardCap`, `EnableLiveSmallBypass`, `ReadSealedHoldoutData`.

### 5.3 Functions on Objects (FoO)

Read-only, deterministic functions exposed over the Semantic Layer:
- `trace_full_lineage(rid)` -> returns ordered upstream/downstream DAG across all planes (filtered by caller Markings).
- `query_experience_bank(market_family, regime_filter, horizon_spec)` -> retrieves structured ACO `ExperienceRecord` entries bound strictly to `M:DATA_DEV`.
- `inspect_authorized_representations(campaign_rid)` -> unifies `alpha-domain::representation` tool capability matching with Ontology `DatasetView` permissions.
- `summarize_runtime_twin(runtime_instance_rid)` -> combines PG Twin objects (`PositionState`, `OrderLifecycle`, `SentinelAlert`) with ClickHouse Time-Series Properties (PnL, slippage, latency).
- `check_cutover_readiness(rollout_rid)` -> verifies `ReleaseUnit -> GateVerdict -> live RuntimeInstance` identity alignment before cutover.

## 6. Dynamic / AI Layer & Security Model

### 6.1 Mandatory Markings & CBAC (Palantir-Style Security)

Every Principal (Human Operator, Governance Signer, Research Agent, Collector, Reconciler, Runtime Twin Exporter) receives an explicit capability profile containing:
- **Cleared Mandatory Markings** (conjunctive: caller must hold **every** marking attached to an Object or Link to see it):
  - `M:DATA_DEV` — training/development data and pre-holdout results
  - `M:DATA_IND_SELECT` — independent selection datasets/evaluations
  - `M:DATA_SEALED_HOLDOUT` — sealed holdout datasets/claims (permanently withheld from Research Agents)
  - `M:GOV_SIGNING` — governance signing and approval issuance
  - `M:RUNTIME_OBSERVE` — read-only Runtime Twin visibility
  - `M:RUNTIME_DEESCALATE` — pause / emergency cancel control
  - `M:RUNTIME_RESUME` — resume authority (human-only)
  - `M:OPS_RELEASE` — release/gate/cutover authority
- **Allowed Action Types** (whitelist per principal + tenant + budget/object scope).

Security trimming executes inside `hft-ontology-engine` before serialization. Unauthorized objects and links are omitted without revealing existence or property values (fail-closed).

### 6.2 Unified Ontology Agent Gateway

`research-core/platform/src/agent_api.rs` evolves from three fixed RPCs into a single, marking-enforced **Ontology Tool Surface**:

| Endpoint | Semantics | Guardrail |
| --- | --- | --- |
| `ontology.schema.describe` | Inspect authorized Object/Link/Action definitions | Filtered to caller's allowed types |
| `ontology.object.get` / `search` | Typed query over Objects and Time-Series summaries | Mandatory Marking intersection enforced in SQL/engine |
| `ontology.link.traverse` | Bounded-depth graph traversal (`max_depth <= 4`, `max_nodes <= 256`) | Every hop enforces Marking intersection |
| `ontology.function.call` | Invoke registered read-only FoO | Deterministic, bounded memory/timeout |
| `ontology.action.validate` | Dry-run precondition and budget verification | Side-effect free |
| `ontology.action.apply` | Execute an authorized Action (or create `PendingApproval` for human-gated Actions) | Requires exact capability grant + idempotency key |

## 7. Crate & Workspace Placement (Preserving 6-Workspace Hygiene)

No new Cargo workspace is required initially; Ontology components fit cleanly into Monday's existing `rust_hft/workspaces.json`:

| Crate / Module | Workspace Owner | Responsibility | Forbidden Dependencies |
| --- | --- | --- | --- |
| `hft_research_platform::ontology::schema` (Phase 1 bootstrap; extracts to `hft-ontology-schema` in `shared` post-Wave-3) | `control` initially, then `shared` (`rust_hft/shared/Cargo.toml`) | Pure Rust RIDs, Object/Link/Interface/Action descriptors, Mandatory Markings, CBAC evaluation logic, canonical serialization (zero DB/network imports) | No `sqlx`, `reqwest`, `axum`, `duckdb`, `clickhouse`, `burn`, `risk`, `execution` |
| `hft_research_platform::ontology::{engine, pg}` (Phase 2+) | `control` (`rust_hft/research-core/platform/Cargo.toml`) | PG Object Store V2 projection & tables, Link index, CH TSP adapter, Action dispatcher, Marking-trimmed query engine, upgraded `agent_api` | No `hft-execution`, `hft-risk`, `burn` (and no retired ONNX / Gen-1 collector crates) |
| `hft-runtime-twin-exporter` (Phase 4, post-Wave-3) | `runtime` (`rust_hft/runtime/Cargo.toml`) | Async read-only serializer projecting `RuntimeInstance`, `OmsState`, `PortfolioState`, `SentinelState`, `SignedRuntimeAttributionEvent` to Ontology ingest contract | No `hft-ontology-engine`, `sqlx`, `alpha-domain`, `alpha-engine`, LLM clients |

## 8. Consequences & Trade-Offs

### Positive
- **Single operational truth across all five planes**: Operators and Agents share one strongly typed Object/Link vocabulary from raw exchange ticks through training, promotion, live execution twin, and post-trade attribution.
- **Eliminates scattered control glue**: Action Types centralize validation, fencing, idempotency, signing checks, and readback enforcement.
- **Unlocks real closed-loop research**: Structured `ExperienceRecord` (ACO) objects and marking-safe graph traversal let Research Agents learn from prior failures without risking holdout contamination.
- **Zero compromise on live trading safety**: The Dual-Tier boundary preserves microsecond determinism and local cryptographic enforcement in `hft-live`.

### Costs & Risks
- **Schema discipline overhead**: Every new domain artifact must register its RID, ObjectType, LinkTypes, and Markings in `hft-ontology-schema` rather than adding ad-hoc JSON files.
- **Transitional dual-view period**: During migration Phases 2–5, existing DuckDB/PG tables remain authoritative while Ontology projections prove byte/hash parity.
- **Projection lag on Runtime Twin**: Because the Runtime Twin is async read-only to protect hot-path latency, Ontology views of live positions/orders are eventually consistent (stamped with `observed_at` and sequence number) and must never be used as live pre-trade risk truth.

## 9. Rejected Alternatives

- **Putting dynamic Ontology storage/interpreter inside `hft-live`**: Breaks deterministic latency, violates zero-DB runtime isolation, and introduces unacceptable execution failure modes.
- **Using an external graph database (Neo4j / RDF triple store)**: Adds another operational database to secure, fence, and reconcile alongside PG and ClickHouse; PostgreSQL transactional Object/Link tables + ClickHouse TSP provide stronger ACID guarantees for financial/research governance.
- **Unrestricted LLM-to-Ontology write access**: Violates holdout isolation, budget governance, and live-trading fail-closed gates.

## 10. Approval & Next Step

This ADR is **Proposed**. Upon user review and approval:
1. Update `docs/agents/domain.md` and `docs/architecture/REPOSITORY_LAYOUT.md` to reference `ADR-0004`.
2. Begin **Phase 1** of [2026-12-02-monday-v3-ontology-migration.md](../plans/2026-12-02-monday-v3-ontology-migration.md) (`hft-ontology-schema` crate in the `shared` workspace).
