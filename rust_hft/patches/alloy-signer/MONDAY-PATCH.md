# Monday RUSTSEC-2026-0387 k256 0.14 migration patch

Upstream: `alloy-signer 1.8.3`, `MIT OR Apache-2.0`, from crates.io.
Registry archive SHA-256:
`43f447aefab0f1c0649f71edc33f590992d4e122bc35fb9cdbbf67d4421ace85`.

Changes from upstream `alloy-signer 1.8.3`:
- Add `[workspace]` so Cargo treats this patch as a standalone package.
- Point `alloy-primitives` to `../alloy-primitives` (`1.7.3` with `k256 0.14`).
- Upgrade `elliptic-curve` and `k256` from `0.13` to `0.14`, resolving
  `crypto-bigint >= 0.7.8` (patched for `RUSTSEC-2026-0387`).
- Migrate `src/utils.rs` from `ToEncodedPoint::to_encoded_point` to
  `ToSec1Point::to_sec1_point`.

Remove this local patch once upstream `alloy-rs/core#1147` and `alloy-rs/alloy#4445`
publish `k256 0.14` releases and `polymarket_client_sdk_v2` adopts them.
