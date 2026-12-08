# Research Core Validation

Do not run every Rust workspace for a scoped `research-core` change.

Use targeted checks in the owning workspace:

```bash
cargo test --manifest-path rust_hft/shared/Cargo.toml -p hft-research-manifest --locked
cargo test --manifest-path rust_hft/shared/Cargo.toml -p hft-factor-dsl --locked
cargo test --manifest-path rust_hft/shared/Cargo.toml -p hft-cex-research-input --locked
cargo test --manifest-path rust_hft/research-core/platform/Cargo.toml --features release-verification,publisher --locked
cargo test --manifest-path rust_hft/runtime/Cargo.toml -p hft-live --no-default-features --test deployment_envelope --locked
cargo check --manifest-path rust_hft/data-pipelines/Cargo.toml -p hft-collector --locked
```

After changing workspace membership, shared feature flags, or runtime integration, validate the workspace graph:

```bash
bash .github/scripts/test-rust-workspaces.sh
```

Use broader package checks only for the ownership boundaries changed by the patch. Full workspace and all-feature checks are release-lane work.
