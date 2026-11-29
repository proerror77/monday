# Monday RUSTSEC-2026-0387 k256 0.14 migration patch

Upstream: `alloy-primitives 1.7.3`, `MIT OR Apache-2.0`, from crates.io.
Registry archive SHA-256:
`d5e9dbd49258ac3ab893a481d46be29b58be7f734dcac46cd80b6b13ee36566c`.

Changes from upstream `alloy-primitives 1.7.3`:
- Add `[workspace]` so Cargo treats this patch as a standalone package.
- Upgrade optional `k256` dependency from `0.13` to `0.14`, resolving
  `crypto-bigint >= 0.7.8` (patched for `RUSTSEC-2026-0387`).
- Migrate `Address::from_public_key` in `src/bits/address.rs` from
  `ToEncodedPoint::to_encoded_point` to `ToSec1Point::to_sec1_point`.

Remove this local patch once upstream `alloy-rs/core#1147` and `alloy-rs/alloy#4445`
publish `k256 0.14` releases and `polymarket_client_sdk_v2` adopts them.
