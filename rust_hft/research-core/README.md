# Research Core

Shared Rust schemas and stateless CI release tools.

This tree owns deterministic schemas and validation for:

- manifests (`manifest`)
- factor DSL (`factor-dsl`)
- CEX market/feature input contracts (`cex-input`)
- worker contracts and IO (`worker-contracts`, `worker-io`)
- stateless CI release tools (`platform`: `research-release-publisher`, `research-release-capability`)

The legacy Rust CEX offline research workspace (`alpha-harness`, `alpha-store`, `alpha-engine`, `alpha-domain`, `research-core/{ml,materializer,search-kernel,agent-improvement}`) and bundled DuckDB (`libduckdb-sys`) have been retired.

It does not own hot-path execution, exchange adapters, order routing, runtime authority, or LLM orchestration.
