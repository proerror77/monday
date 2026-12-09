# Research Core

Shared Rust schemas and immutable input codecs.

This tree owns deterministic schemas and validation for:

- manifests (`manifest`)
- factor DSL (`factor-dsl`)
- CEX market/feature input contracts (`cex-input`)

The legacy Rust CEX offline research workspace (`alpha-harness`, `alpha-store`, `alpha-engine`, `alpha-domain`, `research-core/{ml,materializer,search-kernel,agent-improvement}`), bundled DuckDB (`libduckdb-sys`), and the research platform/worker crates (`research-core/{platform,worker-contracts,worker-io}`) have been retired under ADR-0006.

It does not own hot-path execution, exchange adapters, order routing, runtime authority, or LLM orchestration.
