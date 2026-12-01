# Monday RUSTSEC-2026-0620 curve25519-dalek 5.1.0 migration patch

Upstream: `ed25519-dalek 2.2.0`, `BSD-3-Clause`, from crates.io.
Registry archive SHA-256:
`70e796c081cee67dc755e1a36a0a172b897fab85fc3f6bc48307991f64e4eca9`.

Monday's own crates in `shared`, `research-core`, `research-core/platform`,
and `runtime` use upstream `ed25519-dalek 3.0.0` directly from crates.io.
This patch covers only transitive `ed25519-dalek ^2.1` requested by
`binance-sdk 61.0.0` in `data-pipelines` and `runtime`.

Changes from upstream `ed25519-dalek 2.2.0`:
- Add `[workspace]` so Cargo treats this patch as a standalone package.
- Upgrade `curve25519-dalek` from `4` to `5.1.0` (patched for
  `RUSTSEC-2026-0620`) and `sha2` from `0.10` to `0.11` (`digest 0.11`).
- Update `digest::generic_array::typenum::U64` imports to
  `digest::array::typenum::U64` in `src/signing.rs`, `src/verifying.rs`, and
  `src/hazmat.rs`, and remove the obsolete `#[allow(deprecated)]` attribute on
  `Scalar::from_bits` in `src/signature.rs`.

Remove this local patch once upstream `binance/binance-connector-rust`
(`binance-sdk`) adopts `ed25519-dalek 3` or gates `ed25519-dalek` behind
`openssl-tls`.
