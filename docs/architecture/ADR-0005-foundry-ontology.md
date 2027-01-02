# ADR-0005: MDN Foundry is Monday's only Ontology engine

- **Status:** Accepted on 2026-12-03 by the owner.
- **Date:** 2026-12-03
- **Scope:** Where Monday's Ontology is defined, stored and served. This record changes
  no research, governance, risk, execution or release behavior.
- **Supersedes:** [ADR-0004](ADR-0004-monday-v3-palantir-ontology-architecture.md) and its
  retired 2026-12-02 migration plan (removed from the working tree; recoverable in Git history).
- **Preserves:** ADR-0001 without the ADR-0004 amendments, ADR-0002, ADR-0003, and every
  holdout, signing, risk and execution invariant.

## Problem

Monday has two Ontology engines. MDN Foundry is a general engine with the same owner.
ADR-0004 builds a second engine in Rust.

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
2. Keep Monday's definitions in a separate repository,
   [`monday-foundry-solution`](https://github.com/proerror77/monday-foundry-solution). MDN
   Foundry installs them as a Solution. That repository records the exact engine build.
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
| `monday-foundry-solution` 0.1.0 | Implemented. Public repository with a protected `main`. CI passed at `bf12518cf84e6c25c221e2dcf4637970fa1f8fa6` |
| Isolated Docker environment | Implemented for local tests. It is not the durable record |
| First slice | Records the merged December studies. It shows the November claim of #1456 as disputed by the earlier look of #1450 |
| Read-only projections from Monday | Proposed |
| Cloud deployment | Not decided |

## Retirement of V3

| Step | Remove | Check first | State |
| --- | --- | --- | --- |
| 1 | `ploy-research/src/ontology_projection.rs` | No caller outside its tests | Removed on 2026-12-03 |
| 2 | `apps/live/src/runtime_twin.rs` and the `--ontology-*` options of `hft-live` | No deployed unit passes these options | Removed on 2026-12-03 |
| 3 | `research-core/platform/src/ontology`, `researchctl ontology`, the `ontology_gateway` setting, the V3 tests and their CI step | No database has an `ontology` schema. If one has, keep the applied SQL as a read-only record | Code removed on 2026-12-03. No database was reachable for the check, so the SQL stays as a record |
| 4 | `rust_hft/shared/ontology-schema` | No dependent crate remains | Removed in PR #1473 (`9bb067880`) |

Do not remove `hft_control.proto`, the gRPC operator control from #1460, or `agent_api.rs`.
They are not Ontology code. Keep the superseded ADR-0004 tombstone as a record; the retired migration plan remains in Git history.

## Consequences

- [Rust-only research](RESEARCH_MODEL_BOUNDARY.md) does not change. Later,
  [ADR-0006](ADR-0006-python-allowed.md) ended the Rust-only rule. The definitions and
  guards of the Solution are outside Monday, and no Monday crate depends on them.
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
