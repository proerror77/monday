# Rust Workspace

Use the repository-root `AGENTS.md` for authority, delivery, evidence, and validation.
This directory contains one unified Cargo workspace (`Cargo.toml` + `Cargo.lock`,
46 crates, Rust 1.98.1, resolver 2), registered in `workspaces.json` as `core`.

Select packages with `cargo ... --manifest-path rust_hft/Cargo.toml -p <crate> --locked`
or `scripts/cargo-scoped.sh`. Crate isolation and hot-path boundaries are enforced
mechanically by `.github/scripts/test-rust-workspaces.sh` (`cargo tree` closures),
`.github/scripts/check-structural-ratchets.sh` (zero `too_many_arguments` allows),
and `clippy.toml` (wall-clock ban outside explicit boundary `#[expect]` sites).

For module ownership and dependency rules, read `ARCHITECTURE.md` and
`../docs/architecture/REPOSITORY_LAYOUT.md`. Retired workspaces (`prediction-markets`,
`alpha-harness` / `research-core/Cargo.toml`, `native/libduckdb-sys`, and the paused
PG/CH control-plane platform) must not return.
