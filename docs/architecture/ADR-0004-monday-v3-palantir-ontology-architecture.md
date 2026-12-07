# ADR-0004: Monday V3 Full-Stack Palantir Ontology Architecture (Superseded)

- **Status:** Superseded on 2026-12-03 by [ADR-0005](ADR-0005-foundry-ontology.md).
- **Date:** 2026-12-02 (retired 2026-12-03)
- **Replacement:** [ADR-0005: MDN Foundry is Monday's only Ontology engine](ADR-0005-foundry-ontology.md).
- **Scope:** Monday's Ontology definitions live in [`monday-foundry-solution`](https://github.com/proerror77/monday-foundry-solution) on MDN Foundry, not in Rust.
- **Current rule:** Do not extend the frozen Rust V3 Ontology (`hft-ontology-schema`); only its remaining retirement step in ADR-0005 applies.
- **Preserved invariants:** [ADR-0001](ADR-0001-monday-v2-system-boundaries.md) (without ADR-0004 amendments), [ADR-0002](ADR-0002-rust-lob-release-identities.md), [ADR-0003](ADR-0003-ax-agent-execution.md), and all signing, holdout, risk, and execution boundaries.
- **History:** The full original ADR-0004 proposal and its retired 2026-12-02 migration plan remain recoverable in Git history.
