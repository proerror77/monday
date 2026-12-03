# ADR-0005: MDN Foundry is Monday's only Ontology engine

- **Status:** Proposed. This record takes effect when it merges.
- **Date:** 2026-12-03
- **Scope:** Where Monday's Ontology is defined, stored and served. This record changes
  no research, governance, risk, execution or release behavior.
- **Supersedes:** [ADR-0004](ADR-0004-monday-v3-palantir-ontology-architecture.md) and its
  [migration plan](../plans/2026-12-02-monday-v3-ontology-migration.md).
- **Preserves:** ADR-0001 without the ADR-0004 amendments, ADR-0002, ADR-0003, and every
  holdout, signing, risk and execution invariant.

## Problem

Monday has two Ontology engines. MDN Foundry is a general engine with the same owner. It
has typed objects and links, governed actions, field history, markings that PostgreSQL
enforces, process analysis and a workbench. ADR-0004 builds a second engine in Rust.

Two engines give one object two definitions, two permission models, and two places to
correct a defect. The owner decided on 2026-12-03 not to maintain both.

Nothing that this repository deploys depends on V3. These checks ran at `1f0f029ee`:

| Check | Result |
| --- | --- |
| V3 code, SQL, manifest and tests | 14 files, 9,517 lines |
| Object types that no projection or action code names | 14 of 31 |
| Action types that no request can name (no `ActionParams` variant) | 16 of 25 |
| Callers of `project_from_research_ledger` (`research-core/platform/src/ontology/pg.rs:226`), which fills V3 from the research ledger | 0 |
| Implementations of `RuntimeControlBridge` outside tests | 0 |
| Files under `deployment/` that mention the Ontology or the Runtime Twin | 0 |

V3 also did not record the relation that research needed. On 2026-12-02, #1450 reported
November 2026 as an out-of-sample result. Thirteen hours later, #1456 called the same days
an "Untouched Sealed Holdout". Nothing related the two looks.

## Decision

1. MDN Foundry is the only Ontology engine. It owns storage, history, permissions, actions,
   process analysis and the workbench. Do not implement these in Monday.
2. Keep Monday's definitions in a separate repository, `monday-foundry-solution`. MDN
   Foundry installs them as a Solution. The repository pins one engine build by source
   commit and package digest.
3. Freeze V3. Do not add an object type, action, link, endpoint, exporter or consumer.
   Accept only a change that keeps `main` building or corrects a security defect.
4. Retire V3 in the order below. Use one PR for each step.
5. Add an object type only when it has one source of truth, one writer and one reader.
6. Do not move authority. No Ontology action places an order, changes risk, pauses or
   resumes trading, signs, reads holdout rows or dispatches a Campaign. Pause stays local
   to the host.

```mermaid
flowchart LR
  subgraph Monday
    HP[Hot path, risk, execution]
    RL[Campaign seam, DuckDB ledger]
    AR[Raw archive, release receipts]
  end
  DEF[monday-foundry-solution<br/>object, link and action definitions]
  subgraph Foundry[MDN Foundry]
    ENG[Storage, history, markings, process, workbench]
  end
  DEF -->|installed on| ENG
  RL -. later: read-only export .-> ENG
  AR -. later: read-only export .-> ENG
  ENG -->|who looked, which claim stands| R[Researcher or agent]
```

No arrow returns from MDN Foundry to Monday. `hft-live` never depends on MDN Foundry.

## Source of truth

| Objects | Source of truth | Role of MDN Foundry |
| --- | --- | --- |
| Market, Study, Exposure, Holdout Claim, Hypothesis, Finding, Cost Model | MDN Foundry | Owner, in the first slice |
| Dataset, Evidence | Monday repository and research cache, by SHA-256 | Reference by digest |
| Campaign, Candidate, EvaluationRecord, PromotionRecord, ApprovalGrant, DeploymentEnvelope | DuckDB authority ledger | Read-only projection, later |
| RawSegment, data completeness | OSS archive and verifier output | Read-only projection, later |
| Host, release, Gate, rollout | Cloud provider and the receipt of each cutover | Read-only projection, later |
| Order, position, risk state | Local signed log of `hft-live` | Read-only projection, later |

## Implemented and proposed

| Part | State on 2026-12-03 |
| --- | --- |
| `monday-foundry-solution` 0.1.0 | Implemented in a local repository without a remote |
| Engine | MDN Foundry v0.14.0, source `a81c1ec7246a3317c947f416b7f3bb40d744505f`, package SHA-256 `fcc8114c464f9657553044af38234d7b086d91a9cadd40d869e15869a0733534` |
| Isolated Docker environment | Runs on the owner's computer. It has no backup and no TLS. It is not the durable record |
| First slice | Records the December studies. It shows the November claim of #1456 as disputed by the earlier look of #1450 |
| Read-only projections from Monday | Proposed |
| Cloud deployment, MDN Agents, MDN Apollo | Not decided |

## Retirement of V3

| Step | Remove | Check first |
| --- | --- | --- |
| 1 | `ploy-research/src/ontology_projection.rs` | No caller outside its tests |
| 2 | `apps/live/src/runtime_twin.rs` and the `--ontology-*` options of `hft-live` | No deployed unit passes these options |
| 3 | `research-core/platform/src/ontology`, `researchctl ontology`, the `ontology_gateway` setting, the V3 tests and their CI step | No database has an `ontology` schema. If one has, keep the applied SQL as a read-only record |
| 4 | `rust_hft/shared/ontology-schema` | No dependent crate remains |

Do not remove `hft_control.proto`, the gRPC operator control from #1460, or `agent_api.rs`.
They are not Ontology code. Keep the historical ADR and plan as records.

## Consequences

- [Rust-only research](RUST_ONLY_RESEARCH.md) does not change. The definitions and guards of
  the Solution are outside Monday, and no Monday crate depends on them.
- A Study declares a look before it looks. If the local environment is not available,
  record the look later. A recorded fact is never refused. It disputes or breaks the
  claims that it contradicts.
- Markings protect only results that pass through MDN Foundry. An agent that can read this
  repository can still read its reports.

## Alternatives

- **Continue V3.** This keeps two engines.
- **Keep both and synchronize them.** This adds a third component that can be wrong.
- **Put the Solution in this repository.** This adds JavaScript to a Rust-only research tree
  and couples two release cycles.
