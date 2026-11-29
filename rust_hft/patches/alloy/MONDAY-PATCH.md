# Monday RUSTSEC-2026-0387 unused weak-feature isolation patch

Upstream: `alloy 1.8.3`, `MIT OR Apache-2.0`, from crates.io.
Registry archive SHA-256:
`50ab0cd8afe573d1f7dc2353698a51b1f93aec362c8211e28cfd3948c6adba39`.

Changes from upstream `alloy 1.8.3`:
- Add `[workspace]` so Cargo treats this patch as a standalone package.
- Remove unused weak optional-dependency feature forwarding (`alloy-consensus?/serde`,
  `alloy-consensus?/std`, `alloy-eips?/*`, `alloy-genesis?/std`, `alloy-trie?/*`,
  `alloy-provider?/reqwest`, `alloy-rpc-client?/reqwest`, `alloy-transport-http?/*`)
  from `std`, `serde`, and `reqwest*` features so Cargo does not lock unused
  `alloy-consensus 1.8.3 -> k256 0.13 -> crypto-bigint 0.5.5` edges.

Remove this local patch once upstream `alloy-rs/core#1147` and `alloy-rs/alloy#4445`
publish `k256 0.14` releases and `polymarket_client_sdk_v2` adopts them.
