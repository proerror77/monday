# Monday RUSTSEC-2026-0387 k256 0.14 migration patch

Upstream: `alloy-signer-local 1.8.3`, `MIT OR Apache-2.0`, from crates.io.
Registry archive SHA-256:
`f721f4bf2e4812e5505aaf5de16ef3065a8e26b9139ac885862d00b5a55a659a`.

Changes from upstream `alloy-signer-local 1.8.3`:
- Add `[workspace]` so Cargo treats this patch as a standalone package.
- Point `alloy-primitives` and `alloy-signer` to the sibling patches and upgrade
  `k256` and optional `elliptic-curve` from `0.13` to `0.14`, resolving
  `crypto-bigint >= 0.7.8` (patched for `RUSTSEC-2026-0387`).
- Remove unused Ethereum transaction-envelope `alloy-consensus` / `alloy-network`
  dependencies and the unused `yubihsm` dev-dependency so Cargo does not lock
  `alloy-consensus 1.8.3 -> k256 0.13 -> crypto-bigint 0.5.5`.
- Convert `(k256::ecdsa::Signature, RecoveryId)` to `alloy_primitives::Signature`
  via `Signature::from_bytes_and_parity(&sig.to_bytes(), recid.is_y_odd())`.
- Migrate `src/private_key.rs` from `to_encoded_point` to `to_sec1_point`, and
  generate random keys via zeroizing rejection sampling into `SigningKey::from_bytes`
  to preserve the existing `rand 0.8` `random_with` API.

Remove this local patch once upstream `alloy-rs/core#1147` and `alloy-rs/alloy#4445`
publish `k256 0.14` releases and `polymarket_client_sdk_v2` adopts them.
