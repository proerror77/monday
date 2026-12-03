# Monday V3 Full-Stack Palantir Ontology Migration Plan

- **Status:** Stopped on 2026-12-03 by [ADR-0005](../architecture/ADR-0005-foundry-ontology.md). Do not start another phase or slice. Legacy retirement, the last phase, now covers V3 itself.
- **Delivered before the stop:** Code and CI only. No deployed configuration uses it, no request can name 16 of 25 action types, and nothing calls the projection from the research ledger. Phase 1+2 merged (#1452, `4704f6642`); Phase 3+5 merged (#1458, `f3ff5bc04`); Slice 1 (`/ontology` orchestrator/researchctl wiring + real PG 15 E2E CI gate, #1461, `7649ee3ac`); Slice 2 (Phase 4 `hft-live` off-hot-path `RuntimeTwinExporter` + gRPC `PauseTrading` bridge + `ADR-0004` registration, #1462, `b0d29069c`); Slice 3 (`hft-ontology-schema` extracted to `rust_hft/shared` + `ploy-research` Prediction Cohort / Loop Run onboarding).
- **Date:** 2026-12-03
- **Wave 3/4 Coordination Rule:** Wave 3 (#1453, #1454, #1455) and Wave 4 (#1457, #1459, #1460) have merged. `hft_control.proto` permanently omits `ResumeTrading`, so `RequestRuntimeResume` stays permanently fail-closed on in-band RPC (resuming requires a newly signed `DeploymentEnvelope` and governed process restart).
- **Authority Boundary:** Code and offline migration only. Does not apply production database migrations, deploy cloud infrastructure, authorize research compute, or enable `LiveSmall`.
- **Target Architecture:** [ADR-0004: Monday V3 Full-Stack Palantir Ontology Architecture](../architecture/ADR-0004-monday-v3-palantir-ontology-architecture.md)

## 1. Migration Strategy

Monday migrates to a full-stack Palantir Ontology using a **Strangler-Fig, projection-first** sequence across six bounded phases:

1. **Pure static schema first** — zero runtime behavior change.
2. **Read-only semantic projection second** — prove cross-plane lineage and Marking enforcement without touching production write paths.
3. **Governed Actions third** — wrap existing transactional PG/Governance state machines in declarative Action Types while keeping exact hashes and signatures identical.
4. **Runtime Twin fourth** — connect `hft-live` asynchronously as a read-only digital twin plus signed control intake, verifying zero hot-path overhead and zero research dependency leakage.
5. **Dynamic AI Layer fifth** — upgrade `agent_api.rs` to the Marking-trimmed Ontology Tool Surface and activate structured ACO `ExperienceRecord` feedback.
6. **Multi-family & Ops convergence last** — onboard Prediction Markets and Operations (`ReleaseUnit`, `GateVerdict`, `RolloutTransition`), then retire superseded glue code only after independent readback.

```mermaid
flowchart LR
    P0["Phase 0\nADR-0004 Freeze"] --> P1["Phase 1\nhft-ontology-schema\n(shared workspace)"]
    P1 --> P2["Phase 2\nRead-Only Semantic\nProjection + FoO"]
    P2 --> P3["Phase 3\nKinetic Action Types\n(Research & Gov + ACO)"]
    P3 --> P4["Phase 4\nRuntime Control Twin\n(Async Out + Signed In)"]
    P4 --> P5["Phase 5\nOntology Agent Gateway\n(Dynamic / AI Layer)"]
    P5 --> P6["Phase 6\nPrediction & Ops Unification\n+ Legacy Retirement"]
```

## 2. Detailed Phases

### Phase 0 — Architecture Baseline & Contract Freeze (Current Deliverable)

- **Deliverables:**
  - [ADR-0004](../architecture/ADR-0004-monday-v3-palantir-ontology-architecture.md)
  - This migration plan
- **Exit Criteria:** User confirms full-stack scope, Dual-Tier hot-path boundary, RID format, Mandatory Marking matrix, and Phase 1 start.
- **Validation:** `git diff --check`.

---

### Phase 1 — Static Ontology Schema & Marking Kernel (`hft-ontology-schema`)

- **Goal:** Establish the zero-dependency, compile-time Ontology metadata and security-marking contract crate owned by `rust_hft/shared/Cargo.toml`.
- **Concrete Scope:**
  - Create `rust_hft/ontology-schema/` (package `hft-ontology-schema`) registered in `rust_hft/shared/Cargo.toml` and `rust_hft/workspaces.json`.
  - Implement:
    - `Rid` parser/validator (`ri.monday.<plane>.<object_type>.<identity>`) with canonical SHA-256 enforcement for content-addressed types.
    - Static `OntologyRegistry` descriptors for all five planes' `ObjectType`, `Interface`, `LinkType` (with cardinality and marking propagation), and `ActionType`.
    - `MandatoryMarking` (`DataDev`, `DataIndSelect`, `DataSealedHoldout`, `GovSigning`, `RuntimeObserve`, `RuntimeDeescalate`, `RuntimeResume`, `OpsRelease`) and pure fail-closed `PrincipalClearance::can_read` / `can_traverse` / `can_apply_action`.
    - Canonical `ObjectEnvelope`, `LinkRecord`, `ActionRequest`, `ActionAuditRecord`, and `ExperienceRecord` (ACO) wire DTOs with `#[serde(deny_unknown_fields)]`.
- **Focused Validation:**
  - `cargo test --manifest-path rust_hft/shared/Cargo.toml --locked -p hft-ontology-schema`
  - `cargo clippy --manifest-path rust_hft/shared/Cargo.toml --locked -p hft-ontology-schema --all-targets --no-deps -- -D warnings`
  - `bash .github/scripts/test-rust-workspaces.sh` (verify dependency graph isolation: zero DB, HTTP, ML, or execution deps).
- **Stop Rules:** Any introduction of database, network, or research-engine dependencies into `hft-ontology-schema` stops the slice.
- **Rollback:** Pure additive crate; remove package registration if rejected.

---

### Phase 2 — Read-Only Semantic Projection & Lineage Functions (`control` workspace)

- **Goal:** Project existing PostgreSQL control tables (`research.*`), ClickHouse views, and Governance artifacts into an Ontology read model with zero mutation to existing write paths.
- **Concrete Scope:**
  - Add offline additive SQL migration `rust_hft/research-core/platform/sql/ontology_projection.sql`:
    - `ontology.objects` (RID, `object_type`, `interfaces[]`, `markings[]`, `content_sha256`, `revision`, `properties jsonb`, `observed_at`)
    - `ontology.links` (`from_rid`, `link_type`, `to_rid`, `markings[]`, `created_at`)
    - `ontology.time_series_bindings` (RID -> ClickHouse table/series key)
  - Add `ontology` module in `hft-research-platform`:
    - Idempotent projectors reading existing `research.inputs`, `research.views`, `research.build_artifacts`, `research.experiments`, `research.runs`, `research.tasks`, `research.results`, `research.admissions`, `research.revocations`, plus read-only importers for `StrategyBundle` / `RuntimeBundle` / `DeploymentEnvelope`.
    - Marking-enforced Query Engine (`get_object`, `search_objects`, `traverse_links` with strict hop/node limits).
    - Initial Read-Only Functions on Objects (FoO): `trace_full_lineage(rid)` and `inspect_authorized_representations(campaign_rid)`.
- **Focused Validation:**
  - Ephemeral PostgreSQL container tests proving:
    1. Exact RID/SHA parity between existing `research.*` rows and `ontology.objects`.
    2. End-to-end lineage traversal (`DeploymentEnvelope -> RuntimeBundle -> Candidate -> Run -> BuildArtifact -> DataView`).
    3. Negative security tests: a `ResearchAgent` principal with only `M:DATA_DEV` receives zero objects/edges across any `M:DATA_SEALED_HOLDOUT` link (no existence leakage).
  - `cargo test --manifest-path rust_hft/research-core/platform/Cargo.toml --locked`
- **Stop Rules:** Any modification to existing `research.tasks` claim/fencing semantics or any marking bypass in negative tests halts the phase.
- **Rollback:** Drop additive `ontology` schema; existing `research.*` tables are untouched.

---

### Phase 3 — Kinetic Layer: Governed Action Types & ACO Experience Bank

- **Goal:** Route Research and Governance mutations through declarative Ontology `ActionType` dispatchers while preserving exact V1/V2 hashes, Ed25519 signatures, and PG fencing.
- **Concrete Scope:**
  - Add offline additive SQL migration `ontology_actions.sql`:
    - `ontology.action_audits` (append-only, immutable: `action_id`, `action_type`, `principal`, `idempotency_key`, `params_sha256`, `status`, `affected_rids[]`, `receipt_sha256`).
    - `ontology.experience_records` (structured ACO table: `condition`, `action_taken`, `outcome`, `failure_signature`, `source_evaluation_rid`, `dataset_sha256`, `markings[]`).
  - Wrap existing verified implementations in `hft-research-platform` & `alpha-harness` behind typed Action handlers:
    - Research Actions: `ImportVerifiedBuild`, `FreezeCampaign`, `SubmitResearchRun`, `CancelComputeTask`, `RecordTerminalResult`, `DistillExperienceRecord`, `RetireTerminalResources`.
    - Governance Actions: `CreatePromotion`, `ProjectRuntimeBundle`, `IssueApprovalGrant`, `RevokeGrant`, `SignDeploymentEnvelope`.
  - Enforce `DistillExperienceRecord` invariant: reject any source evaluation carrying `M:DATA_IND_SELECT` or `M:DATA_SEALED_HOLDOUT`; only post-verdict verifier principals may write.
- **Focused Validation:**
  - Regression vectors from [governance-contract-inventory.md](../architecture/governance-contract-inventory.md) pass with **bit-for-bit identical** canonical JSON, hashes, and Ed25519 signatures.
  - Idempotency, fence-conflict, revocation-race, and unauthorized-principal rejection tests on ephemeral PG.
  - Negative test proving `ResearchAgent` cannot call `IssueApprovalGrant`, `SignDeploymentEnvelope`, or `DistillExperienceRecord` directly.
- **Stop Rules:** Any hash drift on `monday.runtime_bundle.v1` or `SignedDeploymentEnvelope`, or any relaxation of PG admission/revocation locks, stops the phase.
- **Rollback:** Keep existing CLI/service entrypoints delegating through feature-flagged Action dispatcher until readback parity is confirmed.

---

### Phase 4 — Runtime Control Twin & Signed Control Loop (Full-Stack Connection)

- **Goal:** Bring `Runtime` (`hft-live`, `risk-control`, `oms-core`, `portfolio-core`) into the Ontology as a read-only Digital Twin with signed, locally verified control actions—without touching hot-path determinism.
- **Concrete Scope:**
  - Add lightweight `RuntimeTwinExporter` in `rust_hft/apps/live` (depends only on `hft-ontology-schema` + `hft-governance-contracts`):
    - Periodically and on state change emits bounded, signed JSONL/HTTPS snapshots of `RuntimeInstance`, `TradingAccount`, `PositionState`, `OrderLifecycle`, `RiskPolicy`, `SentinelAlert`, and existing `SignedRuntimeAttributionEvent`.
    - Strictly non-blocking / bounded channel off the trading thread; export drop never stalls market data, risk, or OMS.
  - Add Twin Ingestor in `hft-research-platform` projecting verified runtime snapshots into `ontology.objects` (marked `M:RUNTIME_OBSERVE`) and high-frequency PnL/latency metrics into ClickHouse Time-Series Properties.
  - Implement Runtime Control Actions in `hft-ontology-engine`:
    - `StageDeploymentEnvelope` (delivers signed envelope to runtime intake directory/channel; `hft-live` executes full local verification).
    - `RequestRuntimePause` / `TriggerEmergencyCancel` (`M:RUNTIME_DEESCALATE`).
    - `RequestRuntimeResume` (`M:RUNTIME_RESUME`, human dual-sign only).
  - Implement FoO `summarize_runtime_twin(runtime_instance_rid)`.
- **Focused Validation:**
  - `cargo test --manifest-path rust_hft/runtime/Cargo.toml --locked -p hft-live --no-default-features --features formula-strategy,binance --test deployment_envelope`
  - `cargo test --manifest-path rust_hft/runtime/Cargo.toml --locked -p hft-live --no-default-features --test deployment_artifacts`
  - `bash .github/scripts/test-rust-workspaces.sh` confirming `hft-live` dependency graph contains **no** `hft-ontology-engine`, `sqlx`, `alpha-domain`, or LLM crates.
  - Paper/Shadow integration test verifying end-to-end loop: `SignDeploymentEnvelope` -> `StageDeploymentEnvelope` -> `hft-live` Paper activation -> `RuntimeInstance` + `AttributionEvent` appear in Ontology Twin -> `trace_full_lineage` links back to `Campaign`.
  - Negative test confirming `LiveSmall` remains fail-closed and no `SubmitRawOrder` / `ModifyRiskHardCap` action exists.
- **Stop Rules:** Any hot-path blocking, dependency boundary breach, or weakening of `IntakeError` / nonce / `LiveSmall` checks stops the phase.
- **Rollback:** Disable `RuntimeTwinExporter` config flag; `hft-live` falls back to standalone local attribution log immediately.

---

### Phase 5 — Dynamic / AI Layer: Ontology-Backed Agent Gateway

- **Goal:** Upgrade `research-core/platform/src/agent_api.rs` and `alpha-domain::representation` into the unified Ontology Tool Surface for Research and Engineering Agents.
- **Concrete Scope:**
  - Replace hardcoded 3-RPC capability schema with Marking- and Action-scoped `OntologyCapability` tokens bound to `ontology.schema.describe`, `ontology.object.get/search`, `ontology.link.traverse`, `ontology.function.call`, `ontology.action.validate`, and `ontology.action.apply`.
  - Connect `query_experience_bank` (ACO) and `inspect_authorized_representations` as first-class FoO tools.
  - Add bounded proposal workflow: when an Agent calls an Action requiring human approval (e.g., requesting a new Campaign budget or proposing a Promotion), `ontology.action.apply` records a `PendingProposal` object rather than mutating authority directly.
  - Integrate with existing `research-session` (Codex app-server stdio transport) so Session snapshots record the exact Ontology schema version and capability hash.
- **Focused Validation:**
  - Security regression suite testing loopback-only binding, private capability file permissions, depth/node bounds, Marking redaction, and unauthorized Action rejection.
  - End-to-end offline Agent loop test: Agent queries ACO `ExperienceRecord` + `CexDataView` -> validates `SubmitResearchRun` -> submits pre-approved run -> observes terminal `EvaluationRecord` via `ontology.object.get`.
- **Stop Rules:** Any leak of PG credentials, signing keys, arbitrary SQL/shell execution, or holdout objects to the Agent stops the phase.
- **Rollback:** Keep legacy 3-RPC adapter behind explicit compatibility toggle until Session host transitions cleanly, then delete legacy path per repository no-shim rule.

---

### Phase 6 — Prediction Markets, Operations Convergence & Legacy Cleanup

- **Goal:** Complete full-stack unification across Prediction Markets and Operations, then retire superseded ad-hoc glue paths.
- **Concrete Scope:**
  - Map `prediction-markets` (`PredictionCohort`, `PredictionLoopRun`, `ResearchSnapshot`) onto shared Ontology `Interfaces` (`ResearchLane`, `DatasetView`, `StrategyArtifact`) while keeping event-settlement evaluators completely separate from CEX evaluators.
  - Project Operations objects (`ReleaseUnit`, `GateVerdict`, `RolloutTransition`) into Ontology and add `check_cutover_readiness(rollout_rid)` FoO + `RecordGateVerdict` / `ExecuteCutover` / `ExecuteRollback` Actions.
  - After verified migration and independent readback, remove obsolete duplicate projection helpers and ad-hoc cross-store query scripts.
- **Focused Validation:**
  - Full scoped validation across `shared`, `control`, `research`, `runtime`, and `prediction` workspaces (`rust_hft/scripts/cargo-scoped.sh` + `bash .github/scripts/test-rust-workspaces.sh`).
  - Verify Prediction workspace dependency closure still rejects `alpha-harness`, `hft-collector`, `hft-ontology-engine`, and execution adapters.
- **Stop Rules:** Do not merge CEX and Prediction evaluators; do not retire legacy DuckDB/CLI paths until quiescence, migration receipt, and independent readback proofs exist.

## 3. Cross-Phase Safety & Governance Invariants

1. **No production mutation without separate Gate**: Code merging in Phases 1–6 never activates PG authority, creates cloud resources, or enables `LiveSmall`.
2. **One active writer per contract**: Each phase executes in its own bounded PR/worktree with explicit allowed files and independent verification.
3. **Immutable audit preservation**: Historical DuckDB records, PG migrations, and V1/V2 promotion/envelope hashes stay readable as append-only audit history.
4. **Proportional implementation**: Do not build generic UI builders, dynamic runtime scripting languages, or speculative meta-programming before concrete Research/Governance/Runtime objects consume the schema.

## 4. Immediate Next Action (Upon Approval)

Once [ADR-0004](../architecture/ADR-0004-monday-v3-palantir-ontology-architecture.md) and this plan are approved:
1. Mark ADR-0004 as `Accepted` and register it in `docs/agents/domain.md` and `docs/architecture/REPOSITORY_LAYOUT.md`.
2. Execute **Phase 1**: implement `hft-ontology-schema` in `rust_hft/shared` with complete RID, Registry, Marking, CBAC, and ACO tests.
